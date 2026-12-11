//! Skiff's map drawn to fewer tiers. Like skiff_find.rs, these read the page
//! itself: there is no browser here.

#[test]
fn the_map_can_be_drawn_to_t1_or_t2() {
    let page = include_str!("../src/web/index.html");
    assert!(
        page.contains(r#"<select id="depth" aria-label="Tiers shown">"#),
        "the depth is chosen beside the grouping"
    );
    let pack = page.split_once("function packMap()").expect("packMap").1;
    assert!(
        pack.contains("laneBlocks(v.fields.lanes || [], depth)"),
        "the map packs lanes merged to the chosen depth"
    );
    assert!(
        pack.contains("const k = laneOf.get(t.lane)"),
        "a tile goes in the block its lane was merged into"
    );
    let fly = page.split_once("function flyTo(").expect("flyTo").1;
    assert!(
        fly.contains("L.laneOf.get(tile.lane)"),
        "a notification's card is found in its merged block"
    );
}

#[test]
fn a_block_made_after_its_tiles_does_not_hide_them() {
    let page = include_str!("../src/web/index.html");
    let far = page.split_once("function drawFar()").expect("drawFar").1;
    assert!(
        far.contains(r#"board.insertBefore(be, board.querySelector(".tile"))"#),
        "a new block goes under the tiles already on the board"
    );
}
