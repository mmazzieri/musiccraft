//! Drawing without a graphics card. When the only adapter is the processor (WARP on Windows,
//! llvmpipe or lavapipe on Linux), every frame costs real processor time, so the window draws
//! less: no animations, no timed repaint sooner than [`SOFTWARE_MIN_WAIT`], and spinners that
//! stand still. Input still repaints at once. With a graphics card nothing changes.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static SOFTWARE: AtomicBool = AtomicBool::new(false);

/// The shortest wait before a timed repaint while drawing in software.
pub const SOFTWARE_MIN_WAIT: Duration = Duration::from_millis(250);

/// Whether the window is drawn by the processor.
pub fn is_software() -> bool {
    SOFTWARE.load(Ordering::Relaxed)
}

pub fn set_software(on: bool) {
    SOFTWARE.store(on, Ordering::Relaxed);
}

/// Logs the adapter eframe chose and remembers whether it is the processor. Called once, before
/// the window is made.
pub fn check_drawing(cc: &eframe::CreationContext<'_>) {
    let Some(state) = cc.wgpu_render_state.as_ref() else { return };
    let info = state.adapter.get_info();
    let mut err = std::io::stderr();
    // A closed stderr is no reason to stop.
    writeln!(err, "drawing with {} ({:?}, {:?})", info.name, info.backend, info.device_type).ok();
    if info.device_type == eframe::wgpu::DeviceType::Cpu {
        writeln!(err, "warning: no graphics card; the window is drawn in software, with fewer repaints").ok();
        set_software(true);
    }
}

/// The wait before a timed repaint: never shorter than [`SOFTWARE_MIN_WAIT`] in software.
pub fn capped(wanted: Duration, software: bool) -> Duration {
    if software { wanted.max(SOFTWARE_MIN_WAIT) } else { wanted }
}

/// Asks for a repaint after `wanted`, or later in software.
pub fn repaint_after(ctx: &egui::Context, wanted: Duration) {
    ctx.request_repaint_after(capped(wanted, is_software()));
}

/// Turns egui's animations off in software. MusicCraft has no setting for motion, so it is
/// always so; with a graphics card the style is left as it is.
pub fn calm(ctx: &egui::Context, software: bool) {
    if software {
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
    }
}

/// A spinner; in software a still ring, which asks for no repaint of its own sooner than
/// [`SOFTWARE_MIN_WAIT`], so the frame around it still updates.
pub fn spinner(ui: &mut egui::Ui) -> egui::Response {
    spinner_with(ui, is_software())
}

fn spinner_with(ui: &mut egui::Ui, software: bool) -> egui::Response {
    if !software {
        return ui.spinner();
    }
    // The same size, colour and stroke as egui's spinner.
    let size = ui.style().spacing.interact_size.y;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::new(egui::Role::ProgressIndicator));
    if ui.is_rect_visible(rect) {
        let radius = rect.height().min(rect.width()) * 0.5 - 2.0;
        let color = ui.visuals().strong_text_color();
        ui.painter().circle_stroke(rect.center(), radius, egui::Stroke::new(3.0, color));
        ui.ctx().request_repaint_after(SOFTWARE_MIN_WAIT);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::{SOFTWARE_MIN_WAIT, calm, capped, spinner_with};
    use std::time::Duration;

    /// How soon a frame that draws a spinner asks to be drawn again. The first frames of a
    /// context ask for more frames of their own, so the third is measured.
    fn spinner_wake(software: bool) -> Duration {
        let ctx = egui::Context::default();
        let mut wake = Duration::MAX;
        for _ in 0..3 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                spinner_with(ui, software);
            });
            // The font atlas is not uploaded anywhere here.
            out.textures_delta.clear();
            wake = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay);
        }
        wake
    }

    #[test]
    fn software_drawing_waits_longer_before_the_next_timed_repaint() {
        let quick = Duration::from_millis(16);
        assert!(capped(quick, true) > capped(quick, false));
        assert!(capped(quick, true) >= SOFTWARE_MIN_WAIT);
        assert_eq!(capped(quick, false), quick);
        // A wait already longer is kept.
        let slow = Duration::from_secs(1);
        assert_eq!(capped(slow, true), slow);
    }

    #[test]
    fn software_drawing_has_no_animation_time() {
        let ctx = egui::Context::default();
        let before = ctx.style_of(egui::Theme::Dark).animation_time;
        calm(&ctx, false);
        assert_eq!(ctx.style_of(egui::Theme::Dark).animation_time, before);
        calm(&ctx, true);
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            assert!(ctx.style_of(theme).animation_time < before);
            assert_eq!(ctx.style_of(theme).animation_time, 0.0);
        }
    }

    #[test]
    fn a_spinner_in_software_wakes_the_window_less_often() {
        let gpu = spinner_wake(false);
        let cpu = spinner_wake(true);
        assert!(cpu > gpu, "software {cpu:?}, graphics card {gpu:?}");
        assert!(cpu >= SOFTWARE_MIN_WAIT);
    }
}
