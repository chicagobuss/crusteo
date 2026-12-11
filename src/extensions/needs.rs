//! The "Needs you" strip: Paseo's permission prompts, and what extensions'
//! [`super::NeedsSource`]s say is waiting on you.

use std::rc::Rc;

use gpui_kit::gpui::{
    AnyElement, AnyView, App, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StyleRefinement, Styled, Window, div,
};

use super::{Contributions, Extension, Host};
use crate::toolbars::{STRIP, Side, ToolbarItem};

pub struct NeedsStrip;

impl Extension for NeedsStrip {
    fn contribute(&self, host: &Host, _: &mut Window, _: &mut App) -> Contributions {
        Contributions {
            toolbar_items: vec![Rc::new(NeedsYouStrip {
                needs: host.needs.clone(),
            })],
            ..Default::default()
        }
    }
}

struct NeedsYouStrip {
    needs: Entity<crate::needs_you::NeedsYou>,
}

impl ToolbarItem for NeedsYouStrip {
    fn id(&self) -> &str {
        "needs-you"
    }
    fn title(&self) -> SharedString {
        "Needs you".into()
    }
    fn home(&self) -> (&'static str, Side) {
        (STRIP, Side::Left)
    }
    fn grows(&self) -> bool {
        true
    }
    fn render(&self, _: &mut Window, _: &mut App) -> Option<AnyElement> {
        // Occluded whole, as an item that does not grow is: its prompts are
        // what it draws, and none is a place to drag the window from.
        Some(
            div()
                .size_full()
                .occlude()
                .child(
                    AnyView::from(self.needs.clone())
                        .cached(StyleRefinement::default().size_full()),
                )
                .into_any_element(),
        )
    }
}
