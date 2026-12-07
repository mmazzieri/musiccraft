//! MusicCraft, the desktop app.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use musiccraft_ui::{App, Options};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Fixed install identity; also the Wayland app id.
const APP_ID: &str = "it.mauromazzieri.musiccraft";

/// Window icon, 64x64 RGBA, written by tools/icons.py.
const ICON: &[u8] = include_bytes!("../assets/app-icon/window-64.rgba");

const HELP: &str = "MusicCraft

  musiccraft                        open the window
  musiccraft FILE…                   play these audio files, without adding them to the library;
                                    a window already open plays them instead
  musiccraft --demo                 open it with a demonstration library
  musiccraft --type-paths           ask for paths in the window, not in the system's file chooser
  musiccraft --screenshot FILE.png  save a picture of the window and end
      --view NAME     albums, album, lyrics, artists, songs, genres, radio, services or welcome
      --theme NAME    light or dark
      --language CODE en or it
  musiccraft --version";

/// Set by the start that follows a window closed by a failure of its drawing library: how many
/// such starts came before. The second one draws without the graphics card.
const DRAWING_RETRY: &str = "MUSICCRAFT_DRAWING_RETRY";
/// Starts again after a failure of the drawing library, at most.
const MAX_RETRIES: u8 = 2;

/// Whether the panic that closed the window came from the drawing library.
static DRAWING_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether a panic at this source file is one of the drawing library's (egui-wgpu or wgpu, as
/// built from crates.io), whatever the system writes between folders.
fn from_drawing(file: &str) -> bool {
    file.split(['/', '\\']).any(|part| part.starts_with("egui-wgpu-") || part.starts_with("wgpu-"))
}

/// Draws with the processor when it is offered as an adapter that can show the window, else with
/// the first adapter that can.
fn processor_adapter(native: &mut eframe::NativeOptions) {
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut native.wgpu_options.wgpu_setup {
        setup.native_adapter_selector = Some(Arc::new(|adapters, surface| {
            // Only an adapter that can show the window.
            let usable = |a: &&eframe::wgpu::Adapter| surface.is_none_or(|s| a.is_surface_supported(s));
            let cpu =
                adapters.iter().filter(usable).find(|a| a.get_info().device_type == eframe::wgpu::DeviceType::Cpu);
            cpu.or_else(|| adapters.iter().find(usable)).cloned().ok_or_else(|| "no adapter to draw with".to_owned())
        }));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let retry = std::env::var(DRAWING_RETRY).ok().and_then(|v| v.parse::<u8>().ok()).unwrap_or(0);
    let mut options = Options::default();
    // Read as the system gives them: a file's name need not be text.
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let a = arg.to_string_lossy().into_owned();
        let mut raw = || args.next().ok_or(format!("{a} needs a value"));
        let mut value = || raw()?.into_string().map_err(|v| format!("{} is not text", v.to_string_lossy()));
        match a.as_str() {
            "--demo" => options.demo = true,
            "--type-paths" => options.type_paths = true,
            "--screenshot" => options.screenshot = Some(PathBuf::from(raw()?)),
            "--view" => options.view = value()?,
            "--theme" => options.theme = value()?,
            "--language" => options.language = value()?,
            "--version" | "-V" => {
                println!("MusicCraft {}", musiccraft_ui::version());
                return Ok(());
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("{other} is not an option of MusicCraft\n\n{HELP}").into());
            }
            // A file to play: its whole path, since a window already open may be elsewhere.
            _ => options.files.push(std::path::absolute(&arg).unwrap_or_else(|_| PathBuf::from(&arg))),
        }
    }
    // A start after a failure keeps the files for itself: the window that had them is gone.
    if !options.files.is_empty()
        && retry == 0
        && !options.demo
        && options.screenshot.is_none()
        && musiccraft_ui::hand_over(&options.files)
    {
        return Ok(());
    }
    let shot = options.screenshot.is_some();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("MusicCraft {}", musiccraft_ui::version()))
        .with_app_id(APP_ID)
        .with_icon(egui::IconData { rgba: ICON.to_vec(), width: 64, height: 64 })
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([760.0, 480.0])
        .with_drag_and_drop(true);
    if shot {
        viewport = viewport.with_active(false);
        if cfg!(windows) {
            viewport = viewport.with_window_level(egui::WindowLevel::AlwaysOnBottom);
        }
    }
    let mut native = eframe::NativeOptions { viewport, persist_window: !shot, ..Default::default() };
    if shot {
        // A picture is always of the same size, and leaves no window position behind.
        native.persistence_path = Some(std::env::temp_dir().join("musiccraft-shot.ron"));
    }
    #[cfg(target_os = "macos")]
    if shot {
        native.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_activate_ignoring_other_apps(false);
        }));
    }
    if retry >= MAX_RETRIES {
        processor_adapter(&mut native);
    }
    // The drawing library may panic, at times on the first frame (a buffer it cannot make, #56);
    // the window then starts again by itself instead of being gone.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.location().is_some_and(|l| from_drawing(l.file())) {
            DRAWING_FAILED.store(true, Ordering::Relaxed);
        }
        previous(info);
    }));
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native(
            "MusicCraft",
            native,
            Box::new(move |cc| {
                musiccraft_ui::check_drawing(cc);
                Ok(Box::new(App::new(&cc.egui_ctx, options)))
            }),
        )
    }));
    match run {
        Ok(result) => Ok(result?),
        Err(_) if DRAWING_FAILED.load(Ordering::Relaxed) && retry < MAX_RETRIES => {
            eprintln!("the window could not be drawn; MusicCraft starts again");
            let mut again = std::process::Command::new(std::env::current_exe()?);
            again.args(std::env::args_os().skip(1)).env(DRAWING_RETRY, (retry + 1).to_string());
            if !shot {
                again.spawn()?;
                return Ok(());
            }
            // A picture is asked for by a caller that waits for it: this start ends with the one
            // that takes it.
            let status = again.status()?;
            if status.success() { Ok(()) } else { Err(format!("the picture was not taken ({status})").into()) }
        }
        Err(_) if DRAWING_FAILED.load(Ordering::Relaxed) => {
            Err("the window could not be drawn, not even without the graphics card".into())
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[cfg(test)]
mod tests {
    use super::from_drawing;

    /// A panic is the drawing library's by its crate's folder, on every system; MusicCraft's own
    /// files and other crates are not.
    #[test]
    fn a_panic_of_the_drawing_library_is_told_by_its_file() {
        assert!(from_drawing("/home/a/.cargo/registry/src/index/egui-wgpu-0.37.0/src/renderer.rs"));
        assert!(from_drawing(r"C:\Users\a\.cargo\registry\src\index\wgpu-core-27.0.3\src\device\queue.rs"));
        assert!(!from_drawing("crates/ui/src/software.rs"));
        assert!(!from_drawing("/home/a/.cargo/registry/src/index/egui-0.37.0/src/context.rs"));
        assert!(!from_drawing("src/wgpu_notes.rs"));
    }
}
