// Release builds on Windows are GUI programs; without this, Windows opens a console window behind the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod active_frame;
mod aggs_view;
mod appearance;
mod assets;
mod completion;
mod connect;
mod console;
mod dashboard_alerts;
mod dashboard_history;
mod data_browser;
mod docs_page;
mod explain_view;
mod flagged_lines;
mod fonts;
mod history_list;
mod hits_table;
mod hover_card;
mod language;
mod library;
mod lsp_client;
mod menu_bar;
mod menu_look;
mod monitoring;
mod motion;
mod navigation;
mod paint;
mod palette;
mod profile_view;
mod schema_source;
mod settings;
mod surface;
mod targets;
#[cfg(test)]
mod test_support;
mod themes;
#[cfg(windows)]
mod tray;

use anyhow::{Context as _, Result};
use es_dsl_core::{Index, parse_version};
use gpui_kit::component as gpui_component;
use gpui_kit::component::TitleBar;
use gpui_kit::component::tooltip::TooltipDefaults;
use gpui_kit::{AppContext as _, Bounds, TextRenderingMode, WindowBounds, WindowOptions, px, size};

rust_i18n::i18n!("locales", fallback = "en");

fn main() -> Result<()> {
    let config = dirs::config_dir()
        .context("no user config directory")?
        .join("elasticsearch-deck");
    // Applied before the window exists so the first frame, including the menus built below,
    // already uses the remembered language.
    language::Language::load(&config.join("language.json")).apply();
    // The index for the connected version is downloaded on connect; this one is used until then and
    // when that fails. An argument replaces it, for debugging.
    let index: Index = match std::env::args().nth(1) {
        Some(path) => serde_json::from_slice(
            &std::fs::read(&path).with_context(|| format!("cannot read the index {path:?}"))?,
        )
        .with_context(|| format!("parsing {path:?}"))?,
        None => serde_json::from_slice(include_bytes!("../assets/index-8.19.json"))
            .context("parsing the bundled index")?,
    };
    // Optional override for debugging; connecting to a cluster replaces it with the cluster's version.
    let version = match std::env::args().nth(2) {
        Some(v) => Some(parse_version(&v).with_context(|| format!("bad version {v:?}"))?),
        None => None,
    };
    let client = lsp_client::LspClient::start(index.clone(), version, es_dsl_core::NoFields)?;
    let connections = config.join("connections.json");

    gpui_kit::application()
        .with_assets(assets::AppAssets)
        .run(move |cx| {
            // Lets a `gpui_component.*` key in this crate's locale file override the component's
            // built-in string. Registered before `init`, as the kit documents.
            rust_i18n::extend!(gpui_component);
            gpui_kit::init(cx);
            // Tooltips that replace each other (a row of buttons, the tree) jump between anchors
            // when the pointer moves; sliding between them draws attention to the motion rather
            // than the text. The first tooltip still fades in on its own.
            TooltipDefaults::new()
                .with_move_transition(false)
                .install(cx);
            // Before any theme is applied: `appearance::apply` names the families only if they exist.
            fonts::install(cx);
            // ClearType puts colored fringes on light text over a dark ground, which reads as
            // rough next to the grayscale antialiasing browsers use for such text.
            cx.set_text_rendering_mode(TextRenderingMode::Grayscale);
            console::bind_keys(cx);
            // Bindings first, then menus; `AppMenuBar` (Windows and Linux) reads them from the global state.
            console::set_menus(cx, console::MenuState::default());
            // The default window fills the display or more; ask for a fixed size, centered, that
            // the platform clamps to the screen.
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1280.), px(800.)),
                    cx,
                ))),
                ..TitleBar::window_options()
            };
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                #[cfg(windows)]
                tray::install(window);
                let library = cx.new(|_| library::Library::load(&connections));
                let draft = library.read(cx).draft();
                cx.new(|cx| {
                    console::Console::new(&draft, index, client, library, connections, window, cx)
                })
            });
            cx.spawn(async move |cx| {
                if let Err(e) = opened.await {
                    eprintln!("failed to open window: {e}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    Ok(())
}
