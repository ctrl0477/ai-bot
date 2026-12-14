use std::sync::Arc;

use ai_bot_client::BuiltinPreset;
use ai_bot_desktop::{DesktopAppView, LaunchConfig, text_input::register_text_input_keybindings};
use gpui::{
    App, Application, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, actions,
    prelude::*, px, size,
};

actions!(ai_bot_desktop_app, [Quit]);

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ai_bot_desktop=info,ai_bot_client=info".into()),
        )
        .init();

    let preset = std::env::var("AI_BOT_THEME")
        .ok()
        .and_then(|raw| BuiltinPreset::from_id(raw.trim()))
        .unwrap_or(BuiltinPreset::Bamboo);

    let launch_config = LaunchConfig::from_env();
    let tokio_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to initialize Tokio runtime for ai-bot-desktop"),
    );

    Application::new().run(move |cx: &mut App| {
        register_text_input_keybindings(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());

        let bounds = Bounds::centered(None, size(px(1120.0), px(760.0)), cx);
        let rt = tokio_rt.clone();
        let cfg = launch_config.clone();

        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("ai-bot".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |_, cx| cx.new(|cx| DesktopAppView::new(rt, preset, cfg, cx)),
            )
            .expect("failed to open ai-bot desktop window");

        let _ = window.update(cx, |view, window, cx| {
            let composer_focus = view.composer_focus_handle(cx);
            window.focus(&composer_focus);
            cx.activate(true);
        });
    });
}
