//! Served pace from a usage feed: used while fresh, with local math kept as
//! fallback when absent, malformed, stale, retained, or after windows change.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use usage_source::{
    Failure, Pool, Reading, ServedPoolPace, ServedWindowPace, Severity, Window, dedupe_pools, feed,
    merge, reports, view,
};

const NOW: i64 = 1_800_000_000;
const SERVED_FRESH: &str = "2027-01-15T07:59:00Z";
const SERVED_STALE: &str = "2027-01-15T07:40:00Z";

fn merged_feed(body: &str) -> merge::Merged {
    let snapshot = feed::parse_usage(body).unwrap();
    let mut readings = BTreeMap::new();
    readings.insert(
        "source:0".into(),
        Reading {
            snapshot,
            eligibility: Vec::new(),
        },
    );
    merge::merge(&readings)
}

#[test]
fn served_pace_drives_gauge_table_tooltip_and_json_when_it_differs_from_local() {
    // Local math would pick "weekly" (20% left, halfway through week -> Critical,
    // slack -30, ~4x too fast) and offer "session" for use_before (80% left, 1h).
    // Feed deliberately says "session" is binding with "onpace", slack +7, dial -0.5
    // (-45 deg), ratio 1.8, and a custom use_before on "weekly".
    let body = json!({
        "revision": 9,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:work": {
                "provider": "claude",
                "account_label": "work@example.com",
                "plan": "team",
                "status": "ok",
                "pace": {
                    "window": "session",
                    "known": true,
                    "time_left_percent": 40.0,
                    "elapsed_percent": 60.0,
                    "slack": 7.0,
                    "ratio": 1.8,
                    "dial": -0.5,
                    "severity": "onpace",
                    "use_before": {
                        "window": "weekly",
                        "label": "weekly",
                        "remaining_percent": 20.0,
                        "resets_at": (NOW + 7_200) as f64,
                        "resets_in_s": 7200.0
                    }
                },
                "windows": [
                    {
                        "key": "session",
                        "label": "session",
                        "used_percent": 20.0,
                        "remaining_percent": 80.0,
                        "window_seconds": 18_000.0,
                        "resets_at": (NOW + 3_600) as f64,
                        "pace": {
                            "known": true,
                            "time_left_percent": 40.0,
                            "elapsed_percent": 60.0,
                            "slack": 7.0,
                            "ratio": 1.8,
                            "dial": -0.5,
                            "severity": "onpace"
                        }
                    },
                    {
                        "key": "weekly",
                        "label": "weekly",
                        "used_percent": 80.0,
                        "remaining_percent": 20.0,
                        "window_seconds": 604_800.0,
                        "resets_at": (NOW + 302_400) as f64,
                        "pace": {
                            "known": true,
                            "time_left_percent": 50.0,
                            "elapsed_percent": 50.0,
                            "slack": -12.0,
                            "ratio": 0.5,
                            "dial": 0.4,
                            "severity": "warn"
                        }
                    }
                ]
            }
        }
    })
    .to_string();

    let rows = view::rows(&merged_feed(&body), NOW);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.binding.as_ref().unwrap().key, "session");
    assert_eq!(row.severity, Severity::OnPace);
    assert_eq!(row.slack, "+7");
    assert_eq!(row.needle, Some(-45.0));
    assert!(
        row.tip.contains("1.8x your pace available"),
        "tooltip agrees with served pace: {}",
        row.tip
    );
    let ub = row.use_before.as_ref().expect("served use_before");
    assert_eq!(ub.key, "weekly");
    assert_eq!(ub.remaining_percent, 20.0);

    // Table lines use each window's served pace and severity.
    let lines: Vec<_> = row.groups.iter().flat_map(|g| &g.lines).collect();
    assert_eq!(lines[0].pace.as_deref(), Some("1.8× room"));
    assert_eq!(lines[0].severity, Severity::OnPace);
    assert_eq!(lines[1].pace.as_deref(), Some("2.0× too fast"));
    assert_eq!(lines[1].severity, Severity::Warn);

    // Skiff JSON keeps "on_pace" and matches the row.
    let json = row.to_json();
    assert_eq!(json["binding"], "session");
    assert_eq!(json["severity"], "on_pace");
    assert_eq!(json["slack"], "+7");
    assert_eq!(json["needle"], -45);
    assert_eq!(json["use_before"]["window"], "weekly");
    assert_eq!(json["use_before"]["remaining"], 20.0);
    assert_eq!(json["windows"][0]["severity"], "on_pace");
    assert_eq!(json["windows"][0]["pace"], "1.8× room");
    assert_eq!(json["windows"][0]["binding"], true);
    assert_eq!(json["windows"][1]["severity"], "warn");
    assert_eq!(json["windows"][1]["pace"], "2.0× too fast");
    assert_eq!(json["windows"][1]["binding"], false);
}

#[test]
fn served_null_use_before_stays_null_where_local_would_offer_one() {
    let without_pace = json!({
        "revision": 1,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:home": {
                "provider": "claude",
                "account_label": "home",
                "status": "ok",
                "windows": [{
                    "key": "session",
                    "label": "session",
                    "used_percent": 20.0,
                    "remaining_percent": 80.0,
                    "window_seconds": 18_000.0,
                    "resets_at": (NOW + 3_600) as f64
                }]
            }
        }
    })
    .to_string();

    // Baseline without pace: local use_before_reset offers "session".
    let local_rows = view::rows(&merged_feed(&without_pace), NOW);
    assert_eq!(local_rows[0].use_before.as_ref().unwrap().key, "session");
    assert_eq!(local_rows[0].to_json()["use_before"]["window"], "session");

    // With served pace carrying use_before: null, it must stay null.
    let with_null_ub = json!({
        "revision": 1,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:home": {
                "provider": "claude",
                "account_label": "home",
                "status": "ok",
                "pace": {
                    "window": "session",
                    "known": true,
                    "time_left_percent": 20.0,
                    "elapsed_percent": 80.0,
                    "slack": 60.0,
                    "ratio": 16.0,
                    "dial": null,
                    "severity": "surplus",
                    "use_before": null
                },
                "windows": [{
                    "key": "session",
                    "label": "session",
                    "used_percent": 20.0,
                    "remaining_percent": 80.0,
                    "window_seconds": 18_000.0,
                    "resets_at": (NOW + 3_600) as f64,
                    "pace": {
                        "known": true,
                        "time_left_percent": 20.0,
                        "elapsed_percent": 80.0,
                        "slack": 60.0,
                        "ratio": 16.0,
                        "dial": null,
                        "severity": "surplus"
                    }
                }]
            }
        }
    })
    .to_string();

    let rows = view::rows(&merged_feed(&with_null_ub), NOW);
    assert!(rows[0].use_before.is_none());
    assert_eq!(rows[0].to_json()["use_before"], Value::Null);
    assert_eq!(rows[0].needle, None, "null dial means no needle");
    assert_eq!(rows[0].to_json()["needle"], Value::Null);
}

#[test]
fn served_unknown_pace_keeps_severity_and_exhausted_ratio_zero_renders() {
    let body = json!({
        "revision": 1,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:low": {
                "provider": "claude",
                "account_label": "low",
                "status": "ok",
                "pace": {
                    "window": "credits",
                    "known": false,
                    "time_left_percent": null,
                    "elapsed_percent": null,
                    "slack": null,
                    "ratio": null,
                    "dial": null,
                    "severity": "critical",
                    "use_before": null
                },
                "windows": [{
                    "key": "credits",
                    "label": "credits",
                    "used_percent": 97.0,
                    "remaining_percent": 3.0,
                    "window_seconds": 0.0,
                    "resets_at": 0.0,
                    "pace": {
                        "known": false,
                        "time_left_percent": null,
                        "elapsed_percent": null,
                        "slack": null,
                        "ratio": null,
                        "dial": null,
                        "severity": "critical"
                    }
                }]
            },
            "codex:empty": {
                "provider": "codex",
                "account_label": "empty",
                "status": "ok",
                "pace": {
                    "window": "weekly",
                    "known": true,
                    "time_left_percent": 50.0,
                    "elapsed_percent": 50.0,
                    "slack": -50.0,
                    "ratio": 0.0,
                    "dial": 1.0,
                    "severity": "critical",
                    "use_before": null
                },
                "windows": [{
                    "key": "weekly",
                    "label": "weekly",
                    "used_percent": 100.0,
                    "remaining_percent": 0.0,
                    "window_seconds": 604_800.0,
                    "resets_at": (NOW + 302_400) as f64,
                    "pace": {
                        "known": true,
                        "time_left_percent": 50.0,
                        "elapsed_percent": 50.0,
                        "slack": -50.0,
                        "ratio": 0.0,
                        "dial": 1.0,
                        "severity": "critical"
                    }
                }]
            }
        }
    })
    .to_string();

    let rows = view::rows(&merged_feed(&body), NOW);
    let low = rows.iter().find(|r| r.pool.id == "claude:low").unwrap();
    assert!(low.pace.is_none());
    assert_eq!(low.severity, Severity::Critical);
    assert_eq!(low.slack, "—");
    assert_eq!(low.needle, None);
    assert_eq!(low.to_json()["severity"], "critical");
    assert_eq!(low.to_json()["needle"], Value::Null);

    let empty = rows.iter().find(|r| r.pool.id == "codex:empty").unwrap();
    assert_eq!(empty.pace.unwrap().ratio, Some(0.0));
    assert_eq!(empty.needle, Some(90.0));
    assert_eq!(empty.to_json()["needle"], 90);
    assert_eq!(empty.to_json()["windows"][0]["pace"], "99× too fast");
    assert!(empty.tip.contains("99x too fast"));
}

#[test]
fn malformed_partial_unknown_severity_or_missing_window_pace_falls_back_to_local() {
    let base_windows = json!([
        {
            "key": "codex:primary",
            "label": "codex",
            "used_percent": 80.0,
            "remaining_percent": 20.0,
            "window_seconds": 604_800.0,
            "resets_at": (NOW + 302_400) as f64,
            "pace": {
                "known": true,
                "time_left_percent": 50.0,
                "elapsed_percent": 50.0,
                "slack": 25.0,
                "ratio": 4.0,
                "dial": -0.5,
                "severity": "surplus"
            }
        },
        {
            "key": "all:codex:primary",
            "label": "all:codex",
            "used_percent": 80.0,
            "remaining_percent": 20.0,
            "window_seconds": 604_800.0,
            "resets_at": (NOW + 302_400) as f64
        }
    ]);

    let baseline = json!({
        "revision": 1,
        "served_at": SERVED_FRESH,
        "pools": {
            "codex:work": {
                "provider": "codex",
                "account_label": "work",
                "status": "ok",
                "windows": [
                    {
                        "key": "codex:primary",
                        "label": "codex",
                        "used_percent": 80.0,
                        "remaining_percent": 20.0,
                        "window_seconds": 604_800.0,
                        "resets_at": (NOW + 302_400) as f64
                    }
                ]
            }
        }
    })
    .to_string();
    let expected = view::rows(&merged_feed(&baseline), NOW)[0].to_json();

    let bad_paces = [
        json!("not an object"),
        json!({"known": true, "severity": "surplus"}),
        json!({
            "window": "codex:primary",
            "known": true,
            "time_left_percent": 50.0,
            "elapsed_percent": 50.0,
            "slack": 25.0,
            "ratio": 4.0,
            "dial": -0.5,
            "severity": "bogus",
            "use_before": null
        }),
        json!({
            "window": "codex:primary",
            "known": true,
            "time_left_percent": 50.0,
            "elapsed_percent": 50.0,
            "slack": 25.0,
            "ratio": 4.0,
            "dial": 45.0,
            "severity": "surplus",
            "use_before": null
        }),
        json!({
            "window": "codex:primary",
            "known": true,
            "time_left_percent": 50.0,
            "elapsed_percent": 50.0,
            "slack": 25.0,
            "ratio": 4.0,
            "dial": -0.5,
            "severity": "surplus",
            "use_before": {"window": 123}
        }),
        // Names the mirror window that shown_windows dropped.
        json!({
            "window": "all:codex:primary",
            "known": true,
            "time_left_percent": 50.0,
            "elapsed_percent": 50.0,
            "slack": 25.0,
            "ratio": 4.0,
            "dial": -0.5,
            "severity": "surplus",
            "use_before": null
        }),
        // Names a window key that does not exist at all.
        json!({
            "window": "nonexistent",
            "known": true,
            "time_left_percent": 50.0,
            "elapsed_percent": 50.0,
            "slack": 25.0,
            "ratio": 4.0,
            "dial": -0.5,
            "severity": "surplus",
            "use_before": null
        }),
    ];

    for bad in bad_paces {
        let body = json!({
            "revision": 1,
            "served_at": SERVED_FRESH,
            "pools": {
                "codex:work": {
                    "provider": "codex",
                    "account_label": "work",
                    "status": "ok",
                    "pace": bad,
                    "windows": base_windows
                }
            }
        })
        .to_string();
        let rows = view::rows(&merged_feed(&body), NOW);
        assert_eq!(rows.len(), 1, "account must not be lost for {bad}");
        assert_eq!(
            rows[0].to_json(),
            expected,
            "malformed/unusable pace must fall back completely for {bad}"
        );
    }
}

#[test]
fn stale_and_retained_rows_fall_back_to_local_pace() {
    let make_feed = |served_at: &str| {
        json!({
            "revision": 1,
            "served_at": served_at,
            "pools": {
                "claude:work": {
                    "provider": "claude",
                    "account_label": "work",
                    "status": "ok",
                    "pace": {
                        "window": "weekly",
                        "known": true,
                        "time_left_percent": 50.0,
                        "elapsed_percent": 50.0,
                        "slack": 35.0,
                        "ratio": 9.0,
                        "dial": -0.9,
                        "severity": "surplus",
                        "use_before": {
                            "window": "weekly",
                            "label": "weekly",
                            "remaining_percent": 20.0,
                            "resets_at": (NOW + 3_600) as f64,
                            "resets_in_s": 3600.0
                        }
                    },
                    "windows": [{
                        "key": "weekly",
                        "label": "weekly",
                        "used_percent": 80.0,
                        "remaining_percent": 20.0,
                        "window_seconds": 604_800.0,
                        "resets_at": (NOW + 302_400) as f64,
                        "pace": {
                            "known": true,
                            "time_left_percent": 50.0,
                            "elapsed_percent": 50.0,
                            "slack": 35.0,
                            "ratio": 9.0,
                            "dial": -0.9,
                            "severity": "surplus"
                        }
                    }]
                }
            }
        })
        .to_string()
    };

    // Fresh: uses served surplus pace.
    let fresh = view::rows(&merged_feed(&make_feed(SERVED_FRESH)), NOW);
    assert_eq!(fresh[0].severity, Severity::Surplus);
    assert_eq!(fresh[0].slack, "+35");

    // Stale: falls back to local critical (-30) and suppresses use_before.
    let stale = view::rows(&merged_feed(&make_feed(SERVED_STALE)), NOW);
    assert!(stale[0].stale);
    assert_eq!(stale[0].severity, Severity::Critical);
    assert_eq!(stale[0].slack, "-30");
    assert!(stale[0].use_before.is_none());
    assert_eq!(stale[0].to_json()["windows"][0]["severity"], "critical");

    // Stale feed merged with a fresher daemon report on the same account:
    // row is fresh (daemon confirmed it), yet the old feed's pace snapshot is stale.
    let mut readings = BTreeMap::new();
    readings.insert(
        "source:0".into(),
        Reading {
            snapshot: feed::parse_usage(&make_feed(SERVED_STALE)).unwrap(),
            eligibility: Vec::new(),
        },
    );
    let daemon_update = json!({
        "report": {
            "id": "work",
            "sourceId": "claude",
            "sourceLabel": "Claude",
            "account": {"label": "work"},
            "fetchedAt": SERVED_FRESH,
            "report": {
                "status": "available",
                "windows": [{
                    "id": "seven_day",
                    "label": "Weekly",
                    "usedPct": 80.0,
                    "resetsAt": "2027-01-18T20:00:00Z"
                }]
            }
        }
    });
    readings.insert(
        "paseo:alpha".into(),
        reports::parse_reports("alpha", &[daemon_update], NOW).unwrap(),
    );
    let merged = merge::merge(&readings);
    let rows = view::rows(&merged, NOW);
    assert!(!rows[0].stale);
    assert_eq!(
        rows[0].severity,
        Severity::Critical,
        "stale feed pace is not reused when a daemon refreshes the account"
    );

    // Retained via keep_last_good: clears served pace and falls back to local.
    let mut retained_readings = BTreeMap::new();
    merge::set(
        &mut retained_readings,
        "source:0",
        Some(Reading {
            snapshot: feed::parse_usage(&make_feed(SERVED_FRESH)).unwrap(),
            eligibility: Vec::new(),
        }),
    );
    let failed_feed = json!({
        "revision": 2,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:work": {
                "provider": "claude",
                "account_label": "work",
                "status": "error",
                "windows": []
            }
        }
    })
    .to_string();
    merge::set(
        &mut retained_readings,
        "source:0",
        Some(Reading {
            snapshot: feed::parse_usage(&failed_feed).unwrap(),
            eligibility: Vec::new(),
        }),
    );
    let retained_merged = merge::merge(&retained_readings);
    let retained_pool = &retained_merged.snapshot.as_ref().unwrap().pools[0];
    assert!(retained_pool.pace.is_none());
    assert!(retained_pool.windows[0].pace.is_none());
    let retained_rows = view::rows(&retained_merged, NOW);
    assert!(retained_rows[0].retained);
    assert_eq!(retained_rows[0].severity, Severity::Critical);
    assert_eq!(retained_rows[0].slack, "-30");
    assert!(retained_rows[0].use_before.is_none());
}

#[test]
fn dedupe_and_learn_lengths_drop_pace_when_windows_change() {
    let dummy_window_pace = ServedWindowPace {
        known: true,
        time_left_percent: Some(50.0),
        elapsed_percent: Some(50.0),
        slack: Some(30.0),
        ratio: Some(5.0),
        dial: Some(-0.5),
        severity: Severity::Surplus,
    };
    let dummy_pool_pace = ServedPoolPace {
        window: Some("weekly".into()),
        known: true,
        time_left_percent: Some(50.0),
        elapsed_percent: Some(50.0),
        slack: Some(30.0),
        ratio: Some(5.0),
        dial: Some(-0.5),
        severity: Severity::Surplus,
        use_before: None,
        served_at_unix: NOW,
    };

    // 1. Failed-pool branch of dedupe_pools replaces windows and must not keep
    //    the failed pool's old pace.
    let failed_with_pace = Pool {
        id: "claude:work".into(),
        provider: "claude".into(),
        account_label: "work".into(),
        status: "error".into(),
        failure: Some(Failure {
            status: "error".into(),
            problem: "Rate limited".into(),
            successful_at: NOW - 60,
        }),
        pace: Some(dummy_pool_pace.clone()),
        windows: vec![Window {
            key: "weekly".into(),
            label: "weekly".into(),
            used_percent: 40.0,
            remaining_percent: 60.0,
            window_seconds: 604_800.0,
            resets_at: (NOW + 302_400) as f64,
            pace: Some(dummy_window_pace.clone()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let healthy_daemon = Pool {
        id: "paseo:claude:work".into(),
        provider: "claude".into(),
        account_label: "work".into(),
        status: "ok".into(),
        windows: vec![Window {
            key: "seven_day".into(),
            label: "Weekly".into(),
            used_percent: 41.0,
            remaining_percent: 59.0,
            window_seconds: 604_800.0,
            resets_at: (NOW + 302_400) as f64,
            ..Default::default()
        }],
        ..Default::default()
    };
    let deduped = dedupe_pools(vec![failed_with_pace, healthy_daemon]);
    assert_eq!(deduped.len(), 1);
    assert!(deduped[0].failure.is_none());
    assert!(
        deduped[0].pace.is_none(),
        "failed pool's pace must not stay attached to daemon's windows"
    );

    // 2. learn_lengths changing a window clears that window's and the pool's pace.
    let unknown_len = Pool {
        id: "codex:work".into(),
        provider: "codex".into(),
        account_label: "work".into(),
        status: "ok".into(),
        pace: Some(dummy_pool_pace),
        windows: vec![Window {
            key: "weekly".into(),
            label: "session".into(),
            used_percent: 40.0,
            remaining_percent: 60.0,
            window_seconds: 0.0,
            resets_at: (NOW + 302_400) as f64,
            pace: Some(dummy_window_pace),
            ..Default::default()
        }],
        ..Default::default()
    };
    let with_len = Pool {
        id: "paseo:codex:work".into(),
        provider: "codex".into(),
        account_label: "work".into(),
        status: "ok".into(),
        windows: vec![Window {
            key: "seven_day".into(),
            label: "Weekly".into(),
            used_percent: 40.0,
            remaining_percent: 60.0,
            window_seconds: 604_800.0,
            resets_at: (NOW + 302_400) as f64,
            ..Default::default()
        }],
        ..Default::default()
    };
    let learned = dedupe_pools(vec![unknown_len, with_len]);
    assert_eq!(learned[0].windows[0].window_seconds, 604_800.0);
    assert!(learned[0].pace.is_none());
    assert!(learned[0].windows[0].pace.is_none());
}

#[test]
fn daemon_only_account_is_unchanged_beside_served_feed_account() {
    let feed_body = json!({
        "revision": 1,
        "served_at": SERVED_FRESH,
        "pools": {
            "claude:work": {
                "provider": "claude",
                "account_label": "work@example.com",
                "status": "ok",
                "pace": {
                    "window": "weekly",
                    "known": true,
                    "time_left_percent": 50.0,
                    "elapsed_percent": 50.0,
                    "slack": 12.0,
                    "ratio": 2.0,
                    "dial": -0.25,
                    "severity": "onpace",
                    "use_before": null
                },
                "windows": [{
                    "key": "weekly",
                    "label": "weekly",
                    "used_percent": 80.0,
                    "remaining_percent": 20.0,
                    "window_seconds": 604_800.0,
                    "resets_at": (NOW + 302_400) as f64,
                    "pace": {
                        "known": true,
                        "time_left_percent": 50.0,
                        "elapsed_percent": 50.0,
                        "slack": 12.0,
                        "ratio": 2.0,
                        "dial": -0.25,
                        "severity": "onpace"
                    }
                }]
            }
        }
    })
    .to_string();

    let daemon_update = json!({
        "report": {
            "id": "home",
            "sourceId": "claude",
            "sourceLabel": "Claude",
            "account": {"label": "home@example.com"},
            "fetchedAt": SERVED_FRESH,
            "report": {
                "status": "available",
                "planLabel": "Max",
                "windows": [{
                    "id": "seven_day",
                    "label": "Weekly",
                    "usedPct": 70.0,
                    "resetsAt": "2027-01-19T20:00:00Z"
                }]
            }
        }
    });

    let mut readings = BTreeMap::new();
    readings.insert(
        "source:0".into(),
        Reading {
            snapshot: feed::parse_usage(&feed_body).unwrap(),
            eligibility: Vec::new(),
        },
    );
    readings.insert(
        "paseo:alpha".into(),
        reports::parse_reports("alpha", &[daemon_update], NOW).unwrap(),
    );
    let rows = view::rows(&merge::merge(&readings), NOW);
    assert_eq!(rows.len(), 2);

    let feed_row = rows.iter().find(|r| r.pool.id == "claude:work").unwrap();
    assert_eq!(feed_row.severity, Severity::OnPace);
    assert_eq!(feed_row.slack, "+12");

    let daemon_row = rows.iter().find(|r| r.pool.id == "paseo:home").unwrap();
    assert_eq!(daemon_row.severity, Severity::Critical);
    assert_eq!(daemon_row.slack, "-34");
}
