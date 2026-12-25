//! JLU DrCOM NG — Pure Rust Native Shell (NSH v0.11) desktop application.

pub mod backend;
pub mod hud;
pub mod pages;
pub mod shell;
pub mod store;
pub mod ui;

use nsh_core::desktop::WindowAttributes;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;

use crate::store::Store;

/// Native module root registered for NSH tooling and headless tests.
#[native_module("jlu-drcom-ng/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

/// Application root component.
#[component]
pub fn App() -> impl IntoElement {
    let store = Store::new();
    provide_context(store);
    let mut attrs = WindowAttributes::default();
    attrs.close_on_press = Some(false);
    attrs.min_size = Some(Some(size(px(960.0), px(680.0))));

    app_window()
        .id("main")
        .title("JLU DrCOM NG · 吉林大学校园网认证")
        .default_size(size(px(1120.0), px(780.0)))
        .attributes(attrs)
        .on_close_press(move |_reason| {
            let action = store.config.with_untracked(|c| c.ui.close_action.clone());
            match action.as_str() {
                "tray" => store.quit_app(true),
                "quit" => store.quit_app(false),
                _ => store.show_close_prompt(),
            }
        })
        .content(move || shell::app_shell())
}
