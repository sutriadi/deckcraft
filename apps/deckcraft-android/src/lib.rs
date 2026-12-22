//! DeckCraft for Android, aimed at tablets and foldables.
//!
//! Runs the same [`deckcraft_ui_egui::SlideApp`] as the desktop and web builds, through eframe on
//! a `NativeActivity`. Differences from the other shells:
//!
//! * No native file dialogs: Open, Save and Insert > Pictures go through the Storage Access
//!   Framework, which only Kotlin can reach, so the two sides talk through [`bridge`] files.
//! * A finger drag scrolls (see [`touch`]); a mouse is a real mouse (patched winit in `vendor/`).
//! * No control channel, printing or clipboard hooks yet (egui's own text paste still works).
//!
//! `android_main` is the entry point `NativeActivity` looks for. Everything else compiles on the
//! host too, so `cargo test -p deckcraft-android` covers the bridge without a device.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod bridge;
pub mod files;
pub mod touch;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use craft::host::{AppInfo, Host, Wake};
use craft::platform::open::{FileIntake, IntakeSender};
use craft::settings::Location;
use craft::ui::runtime::InstallSpec;
use craft::window::policy::Frame;
use deckcraft_ui_egui::{Platform, SlideApp};

use bridge::Bridge;
use files::AndroidFiles;

/// How often the bridge folder is checked while a picker or a save is open.
const POLL_EVERY: Duration = Duration::from_millis(200);

/// Where Android keeps its system fonts. The framework's font catalog scans no folders on Android
/// by itself, so they are handed to it.
const SYSTEM_FONT_DIRS: [&str; 3] = ["/system/fonts", "/system_ext/fonts", "/product/fonts"];

/// Wraps the app to feed what the bridge delivers into the file service and the intake.
struct AndroidShell {
    app: SlideApp,
    bridge: Arc<Bridge>,
    files: Arc<AndroidFiles>,
    intake: IntakeSender,
    touch: touch::TouchScroll,
    insets: [f32; 4],
    insets_read: f64,
}

impl AndroidShell {
    /// Keeps the UI clear of the status bar, navigation bar, cutout and keyboard. Targeting API 35+
    /// draws apps edge to edge, so the system bars would otherwise cover the ribbon and status line.
    fn apply_insets(&mut self, raw: &mut egui::RawInput, now: f64) {
        if now - self.insets_read >= 0.25 || self.insets_read > now {
            self.insets_read = now;
            self.insets = self.bridge.insets();
        }
        let ppp = raw.viewports.get(&raw.viewport_id).and_then(|v| v.native_pixels_per_point).unwrap_or(1.0).max(0.1);
        if let Some(full) = raw.screen_rect {
            let [l, t, r, b] = self.insets.map(|px| px / ppp);
            let min = full.min + egui::vec2(l, t);
            let max = full.max - egui::vec2(r, b);
            if max.x - min.x > 100.0 && max.y - min.y > 100.0 {
                raw.screen_rect = Some(egui::Rect::from_min_max(min, max));
            }
        }
    }
}

impl eframe::App for AndroidShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Floating scroll bars only show on hover, which a finger never does: keep them drawn and thick.
        ctx.all_styles_mut(|style| {
            let s = &mut style.spacing.scroll;
            s.floating = true;
            s.bar_width = 18.0;
            s.floating_width = 10.0;
            s.handle_min_length = 48.0;
            s.dormant_handle_opacity = 0.55;
            s.dormant_background_opacity = 0.12;
            s.active_handle_opacity = 0.8;
            s.interact_handle_opacity = 0.95;
            s.foreground_color = true;
        });
        if self.files.pump(&self.intake) {
            ctx.request_repaint_after(POLL_EVERY);
        }
        self.app.logic(ctx);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let now = raw.time.unwrap_or(0.0);
        self.apply_insets(raw, now);
        self.touch.filter(raw, now);
        if self.touch.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100)); // catches a long press
        }
        self.app.raw_input_hook(ctx, raw);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.app.ui(ui);
    }
}

/// Starts the app. `bridge_root` is a folder in the app's private storage shared with the Kotlin side.
pub fn run(options: eframe::NativeOptions, bridge_root: PathBuf) -> eframe::Result {
    eframe::run_native(
        "DeckCraft",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let bridge = Arc::new(Bridge::new(&bridge_root).map_err(|e| format!("bridge folder {}: {e}", bridge_root.display()))?);
            let files = Arc::new(AndroidFiles::new(bridge.clone()));
            let wake_ctx = ctx.clone();
            let wake = Wake::new(move || wake_ctx.request_repaint());
            craft::font_catalog::app::start(craft::font_catalog::app::AppFonts {
                dirs: SYSTEM_FONT_DIRS.iter().map(PathBuf::from).collect(),
                on_change: Some(Arc::new({
                    let wake = wake.clone();
                    move |_| wake.wake()
                })),
                ..Default::default()
            });
            let host = Host::builder(AppInfo { id: "deckcraft", name: "DeckCraft", version: env!("CARGO_PKG_VERSION") })
                .files(files.clone())
                .build();
            let (intake, sender) = FileIntake::new(wake);
            let settings_dir = bridge_root.parent().map(|p| p.join("settings")).unwrap_or_else(|| bridge_root.join("settings"));
            let settings = match std::fs::create_dir_all(&settings_dir) {
                Ok(()) => Location::Dir(settings_dir),
                Err(e) => {
                    log::warn!("preferences stay in memory: {e}");
                    Location::Memory
                }
            };
            let install = InstallSpec::new(craft::host::target::ShellInfo::default(), Arc::new(craft::window::system::NoWindows))
                .app_id(deckcraft_ui_egui::os_window::app_id());
            let platform = Platform { install, host, settings, intake: Some(intake), audio_out: None, control: None, frame: Frame::Native, at_exit: None };
            let mut app = SlideApp::new(&ctx, platform).map_err(|e| format!("DeckCraft could not start: {e}"))?;
            // This fork ships without the community link.
            app.hide_about_community_link();
            if let Err(e) = app.run("file.new", serde_json::json!({})) {
                log::error!("new presentation: {e}");
            }
            Ok(Box::new(AndroidShell { app, bridge, files, intake: sender, touch: touch::TouchScroll::default(), insets: [0.0; 4], insets_read: -1.0 }))
        }),
    )
}

/// The entry point `NativeActivity` calls (named in `AndroidManifest.xml` as `libdeckcraft_android.so`).
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn android_main(app: android_activity::AndroidApp) {
    android_logger::init_once(android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("DeckCraft"));
    let data = app.internal_data_path().unwrap_or_else(|| PathBuf::from("/data/local/tmp"));
    install_panic_report(data.join("crash.txt"));
    let root = data.join("bridge");
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    if let Err(e) = run(options, root) {
        log::error!("DeckCraft stopped: {e}");
    }
}

/// Records a panic where the Kotlin side can show it on the next launch (there is no console on a tablet).
#[cfg(target_os = "android")]
fn install_panic_report(path: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let report = format!("{info}\n\n{}", std::backtrace::Backtrace::force_capture());
        log::error!("panic: {report}");
        let _ = std::fs::write(&path, report);
    }));
}
