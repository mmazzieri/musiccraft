//! An album's pictures looked at large: its cover, back and booklet, one at a time.

use crate::app::App;
use crate::icons::{self, Icon};
use crate::theme::tokens;
use egui::{Key, Rect, TextureHandle, Ui, Vec2};
use musiccraft_engine::Large;
use musiccraft_library::gallery::{Kind, Listing, Picture};
use musiccraft_library::{Item, Meta, Source};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

/// The open viewer.
pub struct Viewer {
    pictures: Vec<Picture>,
    /// The album's folders being looked through, off the window's thread.
    finding: Option<Receiver<Listing>>,
    /// Why the album's pictures may not all be here, to be shown and said.
    listed: Option<&'static str>,
    /// The picture on screen could not be read.
    unreadable: bool,
    /// The album picture that opened the viewer, given the focus back when it closes.
    opener: egui::Id,
    at: usize,
    /// The small picture shown where the album has no picture on this computer.
    shown: (Item, Meta),
    /// The picture on screen, by its key.
    texture: Option<(String, TextureHandle)>,
}

impl Viewer {
    /// Its spoken and written caption: what the picture shows and where it is in the list.
    fn caption(&self, app: &App) -> String {
        let total = self.pictures.len().max(1);
        let kind = match self.pictures.get(self.at).map(Picture::kind) {
            Some(Kind::Front) => "Front cover",
            Some(Kind::Back) => "Back cover",
            Some(Kind::Booklet) => "Booklet",
            Some(Kind::Embedded) | None => "Cover",
        };
        let place = app.lang.f2("{} of {}", app.lang.number(self.at + 1), app.lang.number(total));
        format!("{}, {place}", app.lang.t(kind))
    }

    /// What is said while the viewer is open.
    pub fn spoken(&self, app: &App) -> String {
        if self.finding.is_some() {
            return app.lang.t(FINDING).to_owned();
        }
        let name = self.pictures.get(self.at).map(Picture::name).unwrap_or_default();
        let said = if name.is_empty() { self.caption(app) } else { format!("{}: {name}", self.caption(app)) };
        let mut reasons: Vec<&str> = Vec::new();
        if self.unreadable {
            reasons.push(app.lang.t(UNREADABLE));
        }
        if let Some(why) = self.listed {
            reasons.push(app.lang.t(why));
        }
        reasons.push(&said);
        reasons.join(" ")
    }
}

impl App {
    /// Opens the viewer on the album of `item`, shown with `meta`.
    pub fn view_pictures(&mut self, item: &Item, meta: &Meta, opener: egui::Id) {
        let files = match item.source {
            Source::Local => self.engine.album_files(&item.id),
            _ => Vec::new(),
        };
        // Reading folders and tags can be slow on a network or synced drive: not on this thread.
        let (send, finding) = std::sync::mpsc::channel();
        let looked = std::thread::Builder::new()
            .name("album pictures".to_owned())
            .spawn(move || send.send(musiccraft_library::gallery::list(&files)).ok());
        let (finding, listed) = match looked {
            Ok(_) => (Some(finding), None),
            Err(_) => (None, Some(UNLISTED)),
        };
        let shown = (item.clone(), meta.clone());
        let pictures = Vec::new();
        self.viewer =
            Some(Viewer { pictures, finding, listed, unreadable: false, opener, at: 0, shown, texture: None });
    }

    /// A picture that opens the viewer when it is double-clicked, or with Enter when it has the
    /// focus.
    pub fn picture_opens_viewer(&mut self, ui: &Ui, rect: Rect, item: &Item, meta: &Meta) {
        let id = ui.scope_id().with(("viewer", &item.id));
        let r = ui.interact(rect, id, egui::Sense::click());
        let name = self.lang.t("Album picture");
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, name));
        let keys = r.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Space));
        if r.has_focus() {
            ui.painter().rect_stroke(rect, 4.0, ui.visuals().widgets.active.bg_stroke, egui::StrokeKind::Inside);
        }
        let r = r.on_hover_text(self.lang.t("Double-click to see the album's pictures large"));
        if r.double_clicked() || keys {
            // The compact player has no room for a large picture: the full window comes back.
            if self.compact {
                self.set_compact(ui.ctx(), false);
            }
            self.view_pictures(item, meta, id);
        }
    }
}

/// Said while the album's folders are looked through.
const FINDING: &str = "Looking for the album's pictures…";
/// Said when the album's folders could not be looked through.
const UNLISTED: &str = "The album's folders could not be looked through.";
/// Said when some of the album's folders could not be read.
const PARTIAL: &str = "Some of the album's folders could not be read.";
/// Said when the picture on screen could not be read.
const UNREADABLE: &str = "This picture could not be read.";

/// Draws the viewer, if it is open.
pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(mut viewer) = app.viewer.take() else { return };
    if let Some(finding) = &viewer.finding {
        match finding.try_recv() {
            Ok(listing) => {
                viewer.pictures = listing.pictures;
                viewer.listed = (!listing.whole).then_some(PARTIAL);
                viewer.finding = None;
            }
            Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
            Err(TryRecvError::Disconnected) => {
                viewer.finding = None;
                viewer.listed = Some(UNLISTED);
            }
        }
    }
    let screen = ctx.content_rect();
    // Within the window, however small (the compact player is little more than a row): the
    // caption and the buttons keep their room and the picture takes what is left.
    let room = (screen.size() - Vec2::splat(48.0)).max(Vec2::ZERO);
    let mut open = true;
    let modal = egui::Modal::new(egui::Id::unique("picture-viewer")).show(ctx, |ui| {
        let t = tokens(ui);
        let count = viewer.pictures.len();
        let (back, forward) = ui.input(|i| (i.key_pressed(Key::ArrowLeft), i.key_pressed(Key::ArrowRight)));
        let area = (room - Vec2::new(0.0, 72.0)).max(Vec2::ZERO);
        ui.set_width(area.x.min(1400.0));
        viewer.unreadable = false;
        let mut unreadable = false;
        let picture = match viewer.pictures.get(viewer.at) {
            _ if viewer.finding.is_some() => None,
            Some(p) => {
                let key = format!("view:{:?}:{:?}", p.kind(), p.path());
                let p = p.clone();
                match &viewer.texture {
                    Some((k, h)) if *k == key => Some((h.id(), h.size_vec2())),
                    _ => match app.engine.large_picture(&p) {
                        Large::Ready(big) => {
                            let size = [big.width as usize, big.height as usize];
                            let image = egui::ColorImage::from_rgba_unmultiplied(size, &big.rgba);
                            let h = ui.ctx().load_texture(&key, image, egui::TextureOptions::LINEAR);
                            let out = (h.id(), h.size_vec2());
                            viewer.texture = Some((key, h));
                            Some(out)
                        }
                        Large::Reading => None,
                        Large::Unreadable => {
                            unreadable = true;
                            viewer.unreadable = true;
                            None
                        }
                    },
                }
            }
            // Nothing on this computer: the picture already shown, larger.
            None => {
                let (item, meta) = viewer.shown.clone();
                let id = app.texture(ui.ctx(), &item, &meta);
                // Its own proportions, not a square.
                let size = app.engine.picture(&item, &meta).map(|p| Vec2::new(p.width as f32, p.height as f32));
                id.zip(size)
            }
        };
        let side = area.min_elem().min(area.x.min(1400.0));
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), side), egui::Sense::hover());
        // Whether the reason the list may be short is already written where the picture goes.
        let mut said = false;
        match picture {
            Some((id, size)) if size.x > 0.0 && size.y > 0.0 => {
                let scale = (rect.width() / size.x).min(rect.height() / size.y);
                let fit = Rect::from_center_size(rect.center(), size * scale);
                let r = ui.interact(fit, ui.scope_id().with("large"), egui::Sense::hover());
                let caption = viewer.spoken(app);
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &caption));
                ui.painter().image(
                    id,
                    fit,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            _ if unreadable || (viewer.pictures.is_empty() && viewer.listed.is_some()) => {
                said = !unreadable;
                let why = app.lang.t(if unreadable { UNREADABLE } else { viewer.listed.unwrap_or(UNLISTED) });
                ui.put(rect, egui::Label::new(egui::RichText::new(why).color(t.weak)));
            }
            _ if viewer.finding.is_some() || viewer.pictures.get(viewer.at).is_some() => {
                // Read in the background; the window is asked to draw again until it arrives.
                ui.put(Rect::from_center_size(rect.center(), Vec2::splat(32.0)), egui::Spinner::new());
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            _ => {
                ui.put(
                    rect,
                    egui::Label::new(
                        egui::RichText::new(app.lang.t("This album has no picture on this computer.")).color(t.weak),
                    ),
                );
            }
        }
        ui.add_space(8.0);
        let mut close = false;
        // The buttons first, from the right, so a long file name never pushes them out of the
        // window: the words take what is left, cut short when they do not fit.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let c = ui.button(app.lang.t("Close"));
            if !c.has_focus() && ui.memory(|m| m.focused().is_none()) {
                c.request_focus();
            }
            close = c.clicked();
            let (more, fewer) = (viewer.at + 1 < count, viewer.at > 0);
            let next = ui
                .add_enabled_ui(more, |ui| icons::button(ui, Icon::Right, 22.0, app.lang.t("Next picture"), t.text))
                .inner;
            let prev = ui
                .add_enabled_ui(fewer, |ui| icons::button(ui, Icon::Left, 22.0, app.lang.t("Previous picture"), t.text))
                .inner;
            if (next.clicked() || forward) && viewer.at + 1 < count {
                viewer.at += 1;
            }
            if (prev.clicked() || back) && viewer.at > 0 {
                viewer.at -= 1;
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let name = viewer.pictures.get(viewer.at).map(Picture::name).unwrap_or_default();
                let caption =
                    if viewer.finding.is_some() { app.lang.t(FINDING).to_owned() } else { viewer.caption(app) };
                ui.add(egui::Label::new(caption).truncate());
                if !name.is_empty() {
                    ui.add(egui::Label::new(egui::RichText::new(name).color(t.weak)).truncate());
                }
                // Also under a picture, which may not be all the album has.
                if let Some(why) = viewer.listed.filter(|_| !said) {
                    ui.add(egui::Label::new(app.lang.t(why)).truncate());
                }
            });
        });
        close
    });
    if modal.inner || modal.should_close() {
        open = false;
    }
    if open {
        app.viewer = Some(viewer);
    } else {
        // The large pictures take some megabytes each: they go when the viewer closes.
        app.engine.forget_large_pictures();
        // Back where it was opened from, as a dialog does.
        ctx.memory_mut(|m| m.request_focus(viewer.opener));
    }
}
