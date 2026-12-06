//! The header: controls, what is playing, search; the tabs; the status bar; the play queue and
//! the lyrics.

use crate::app::{Action, App, Tab, View};
use crate::dialogs::Dialog;
use crate::i18n::time;
use crate::icons::{self, Icon};
use crate::table::{TITLE_ROOM, cell_text, small_stars};
use crate::theme::{chosen, place, tokens};
use egui::{Align, Layout, Rect, Sense, Ui, UiBuilder, Vec2, pos2, vec2};
use musiccraft_engine::core::{next_repeat, next_shuffle};
use musiccraft_engine::{Command, NowStatus, Repeat, ShuffleMode};

const HEIGHT: f32 = 62.0;

impl App {
    pub(crate) fn header(&mut self, ui: &mut Ui) {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::hover());
        let compact = self.compact;
        let left = if compact { 130.0 } else { (width * 0.22).clamp(210.0, 300.0) };
        let right = if compact { 150.0 } else { (width * 0.22).clamp(190.0, 290.0) };
        let display = Rect::from_min_max(
            pos2(rect.left() + left + 8.0, rect.top() + 2.0),
            pos2(rect.right() - right - 8.0, rect.bottom() - 2.0),
        );
        let part = |r: Rect| UiBuilder::new().max_rect(r);
        let controls = Rect::from_min_size(rect.min, vec2(left, HEIGHT));
        place(ui, part(controls).layout(Layout::left_to_right(Align::Center)), |ui| self.controls(ui));
        place(ui, part(display), |ui| self.display(ui, display));
        let end = Rect::from_min_max(pos2(rect.right() - right, rect.top()), rect.max);
        place(ui, part(end).layout(Layout::right_to_left(Align::Center)), |ui| {
            if compact {
                let t = tokens(ui);
                if icons::button(ui, Icon::Grow, 26.0, self.lang.t("Full window"), t.text).clicked() {
                    self.act(Action::Compact(false));
                }
                // Said in words: a symbol alone did not tell what it does.
                let mut top = self.engine.settings.keep_on_top;
                if ui.checkbox(&mut top, self.lang.t("On Top")).on_hover_text(self.lang.t("Keep on Top")).clicked() {
                    self.act(Action::KeepOnTop(top));
                }
            } else {
                self.search_field(ui);
            }
        });
    }

    fn controls(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        let now = self.engine.now();
        ui.spacing_mut().item_spacing.x = 2.0;
        if icons::button(ui, Icon::Previous, 32.0, self.lang.t("Previous"), t.text).clicked() {
            self.cmd(Command::Previous);
        }
        let running = matches!(now.status, NowStatus::Playing | NowStatus::Loading);
        let (icon, name) =
            if running { (Icon::Pause, self.lang.t("Pause")) } else { (Icon::Play, self.lang.t("Play")) };
        if icons::button(ui, icon, 42.0, name, t.text).clicked() {
            self.cmd(Command::PlayPause);
        }
        if icons::button(ui, Icon::Next, 32.0, self.lang.t("Next"), t.text).clicked() {
            self.cmd(Command::Next);
        }
        if self.compact {
            return;
        }
        ui.add_space(8.0);
        let (r, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        icons::draw(ui.painter(), r, Icon::Volume, t.weak);
        let mut volume = u32::from(self.engine.settings.volume);
        ui.spacing_mut().slider_width = (ui.available_width() - 14.0).clamp(40.0, 110.0);
        let slider = ui.add(egui::Slider::new(&mut volume, 0..=100).show_value(false));
        let label = self.lang.t("Volume");
        slider.widget_info(|| egui::WidgetInfo::slider(true, f64::from(volume), label));
        if slider.changed() {
            self.cmd(Command::Volume { percent: u8::try_from(volume).unwrap_or(100) });
        }
        slider.on_hover_text(self.lang.f("Volume {}%", volume));
    }

    /// What is playing: picture, names, position, shuffle and repeat.
    fn display(&mut self, ui: &mut Ui, rect: Rect) {
        let t = tokens(ui);
        ui.painter().rect(rect, 8.0, t.display, egui::Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
        let now = self.engine.now();
        let side = rect.height() - 8.0;
        let art = Rect::from_min_size(rect.min + vec2(4.0, 4.0), Vec2::splat(side));
        let Some(item) = now.item.clone() else {
            icons::draw(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(30.0)), Icon::Waves, t.accent);
            return;
        };
        let dark = ui.visuals().dark_mode;
        match self.texture(ui.ctx(), &item, &now.meta) {
            Some(id) => picture(ui, id, art),
            None => icons::blank_cover(ui.painter(), art, &now.meta.album, dark),
        }
        self.picture_opens_viewer(ui, art, &item, &now.meta);
        let side_width = 34.0;
        let middle = Rect::from_min_max(
            pos2(art.right() + 8.0 + side_width, rect.top() + 4.0),
            pos2(rect.right() - side_width - 6.0, rect.bottom() - 2.0),
        );
        // Shuffle and repeat, on both sides of the names.
        let mode = self.engine.queue.mode();
        let at = Rect::from_center_size(pos2(art.right() + 4.0 + side_width / 2.0, rect.center().y), Vec2::splat(30.0));
        place(ui, UiBuilder::new().max_rect(at), |ui| {
            let name = match mode {
                ShuffleMode::Off => self.lang.t("Shuffle: off"),
                ShuffleMode::Songs => self.lang.t("Shuffle: songs"),
                ShuffleMode::Albums => self.lang.t("Shuffle: albums"),
            };
            if icons::toggle(ui, Icon::Shuffle, 26.0, name, mode != ShuffleMode::Off, t.accent, t.weak).clicked() {
                self.cmd(Command::ShuffleBy { mode: next_shuffle(mode) });
            }
        });
        let repeat = self.engine.queue.repeat;
        let at =
            Rect::from_center_size(pos2(rect.right() - 4.0 - side_width / 2.0, rect.center().y), Vec2::splat(30.0));
        place(ui, UiBuilder::new().max_rect(at), |ui| {
            let (icon, name) = match repeat {
                Repeat::Off => (Icon::Repeat, self.lang.t("Repeat: off")),
                Repeat::All => (Icon::Repeat, self.lang.t("Repeat: all")),
                Repeat::One => (Icon::RepeatOne, self.lang.t("Repeat: one song")),
            };
            if icons::toggle(ui, icon, 26.0, name, repeat != Repeat::Off, t.accent, t.weak).clicked() {
                self.cmd(Command::Repeat { mode: next_repeat(repeat) });
            }
        });
        let line =
            |row: f32, h: f32| Rect::from_min_size(pos2(middle.left(), middle.top() + row), vec2(middle.width(), h));
        let (title, sub) = if now.live {
            let station = now.meta.title.clone();
            if now.stream_title.is_empty() {
                (station, self.lang.t("Live radio").to_owned())
            } else {
                (now.stream_title.clone(), station)
            }
        } else {
            let parts = [now.meta.artist.as_str(), now.meta.album.as_str()];
            let sub: Vec<&str> = parts.into_iter().filter(|s| !s.is_empty()).collect();
            (now.meta.title.clone(), sub.join(" — "))
        };
        let spot = line(0.0, 19.0);
        if now.item.is_some() && !title.is_empty() {
            // Only the title's own width answers, so the rest of the line stays free.
            let width =
                ui.fonts_mut(|f| f.layout_no_wrap(title.clone(), egui::FontId::proportional(15.0), t.text).size().x);
            let hit = Rect::from_center_size(spot.center(), vec2(width.min(spot.width()) + 8.0, spot.height()));
            let r = ui.interact(hit, ui.scope_id().with("now title"), egui::Sense::click());
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &title));
            let r = r.on_hover_text(self.lang.t("Go to Current Song"));
            if r.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if r.has_focus() {
                ui.painter().rect_stroke(hit, 4.0, ui.visuals().widgets.active.bg_stroke, egui::StrokeKind::Inside);
            }
            if r.clicked() {
                self.act(Action::GoToCurrent);
            }
        }
        centered(ui, spot, &title, t.text, 15.0);
        let sub = match now.status {
            NowStatus::Loading => self.lang.t("Loading…").to_owned(),
            NowStatus::Elsewhere => self.lang.f("Opened in {}", &now.via),
            _ if !now.via.is_empty() => format!("{sub} · {}", now.via),
            _ => sub,
        };
        centered(ui, line(18.0, 16.0), &sub, t.weak, 13.0);
        let bottom = line(34.0, 20.0);
        if now.live {
            centered(ui, bottom, &time(now.position_ms), t.weak, 12.0);
            return;
        }
        if now.status == NowStatus::Elsewhere {
            let text = self.lang.t("Next goes on with the queue");
            centered(ui, bottom, text, t.weak, 12.0);
            return;
        }
        self.seek_bar(ui, bottom, now.position_ms, now.duration_ms);
    }

    fn seek_bar(&mut self, ui: &mut Ui, rect: Rect, position: u64, duration: u64) {
        let t = tokens(ui);
        let shown = self.seeking.unwrap_or(position).min(duration.max(position));
        let w = 46.0;
        let left = Rect::from_min_size(rect.min, vec2(w, rect.height()));
        let right = Rect::from_min_max(pos2(rect.right() - w, rect.top()), rect.max);
        cell_text(ui, left, &time(shown), t.weak, true, 12.0);
        cell_text(ui, right, &format!("-{}", time(duration.saturating_sub(shown))), t.weak, false, 12.0);
        // Never reversed, however narrow the window.
        let end = (right.left() - 2.0).max(left.right() + 2.0);
        let bar = Rect::from_min_max(pos2(left.right() + 2.0, rect.top()), pos2(end, rect.bottom()));
        let r = ui.interact(bar, ui.scope_id().with("seek"), Sense::click_and_drag());
        let label = self.lang.t("Position in the song");
        let spoken = self.lang.f2("{} of {}", time(shown), time(duration));
        r.widget_info(|| egui::WidgetInfo::slider(duration > 0, shown as f64 / 1000.0, format!("{label}: {spoken}")));
        let track = Rect::from_center_size(bar.center(), vec2(bar.width(), 4.0));
        ui.painter().rect_filled(track, 2.0, t.line);
        let share = if duration > 0 { (shown as f32 / duration as f32).clamp(0.0, 1.0) } else { 0.0 };
        let x = track.left() + track.width() * share;
        ui.painter().rect_filled(Rect::from_min_max(track.min, pos2(x, track.bottom())), 2.0, t.accent);
        ui.painter().circle_filled(
            pos2(x, track.center().y),
            if r.hovered() || r.has_focus() { 6.0 } else { 4.5 },
            t.accent,
        );
        if r.has_focus() {
            ui.painter().rect_stroke(bar, 4.0, ui.visuals().widgets.active.bg_stroke, egui::StrokeKind::Inside);
        }
        if duration == 0 {
            return;
        }
        let at = |x: f32| ((((x - bar.left()) / bar.width()).clamp(0.0, 1.0)) * duration as f32) as u64;
        if let Some(p) = r.interact_pointer_pos()
            && (r.dragged() || r.clicked())
        {
            self.seeking = Some(at(p.x));
        }
        if (r.drag_stopped() || r.clicked())
            && let Some(ms) = self.seeking.take()
        {
            self.cmd(Command::Seek { ms });
        }
        if r.has_focus() {
            let (back, on) = ui.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
                )
            });
            if back {
                self.cmd(Command::Seek { ms: position.saturating_sub(5_000) });
            } else if on {
                self.cmd(Command::Seek { ms: (position + 5_000).min(duration) });
            }
        }
    }

    fn search_field(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        let queue = self.show_queue;
        if icons::toggle(ui, Icon::Queue, 28.0, self.lang.t("Play queue"), queue, t.accent, t.text).clicked() {
            self.show_queue = !queue;
        }
        let hint = match self.view.tab() {
            Tab::Library => self.lang.t("Search the library"),
            Tab::Radio => self.lang.t("Search stations"),
            Tab::Streaming => self.lang.t("Search this service"),
        };
        let field = egui::TextEdit::singleline(&mut self.search)
            .hint_text(hint)
            .desired_width((ui.available_width() - 34.0).max(60.0))
            .margin(egui::Margin { left: 26, right: 6, top: 5, bottom: 5 });
        let r = ui.add(field);
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SearchInput, true, hint));
        let glass = Rect::from_center_size(pos2(r.rect.left() + 14.0, r.rect.center().y), Vec2::splat(13.0));
        icons::draw(ui.painter(), glass, Icon::Search, t.weak);
        if std::mem::take(&mut self.focus_search) {
            r.request_focus();
        }
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.search.clear();
        }
        match self.view.tab() {
            // Services are asked only when the person presses Enter.
            Tab::Radio if enter => {
                self.radio_query.clone_from(&self.search);
                self.act(Action::Show(View::RadioDirectory));
            }
            Tab::Streaming if enter || self.search.is_empty() => self.service_search.clone_from(&self.search),
            _ => {}
        }
    }

    pub(crate) fn tabs(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        let tabs = [
            (Tab::Library, self.lang.t("Library"), View::RecentlyAdded),
            (Tab::Radio, self.lang.t("Radio"), View::Stations),
            (Tab::Streaming, self.lang.t("Streaming"), View::Services),
        ];
        let current = self.view.tab();
        let size = vec2(112.0, 26.0);
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), size.y), Sense::hover());
        let total = size.x * tabs.len() as f32;
        let mut x = bar.center().x - total / 2.0;
        for (tab, name, view) in tabs {
            let rect = Rect::from_min_size(pos2(x, bar.top()), size);
            x += size.x;
            let r = ui.interact(rect, ui.scope_id().with(("tab", name)), Sense::click());
            let on = tab == current;
            r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, on, name));
            chosen(ui, &r, on);
            if r.hovered() {
                ui.painter().rect_filled(rect, 5.0, t.row_hover);
            }
            if r.has_focus() {
                ui.painter().rect_stroke(rect, 5.0, ui.visuals().widgets.active.bg_stroke, egui::StrokeKind::Inside);
            }
            centered(ui, rect, name, if on { t.accent } else { t.text }, 14.5);
            if on {
                let under =
                    Rect::from_min_size(pos2(rect.left() + 18.0, rect.bottom() - 2.5), vec2(rect.width() - 36.0, 2.5));
                ui.painter().rect_filled(under, 1.0, t.accent);
            }
            if r.clicked() {
                self.act(Action::Show(view));
            }
        }
    }

    pub(crate) fn status_bar(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        ui.horizontal(|ui| {
            if let Some(n) = self.engine.notices.last().cloned() {
                let color = if n.error { t.error } else { t.text };
                let text = self.lang.f(&n.text, n.detail_with(self.lang.t(&n.detail)));
                if icons::button(ui, Icon::Close, 18.0, self.lang.t("Dismiss"), t.weak).clicked() {
                    self.act(Action::Dismiss);
                }
                let listed = n.error
                    && !self.engine.not_added.is_empty()
                    && [musiccraft_engine::core::NOT_ADDED, musiccraft_engine::core::NOT_COPIED]
                        .contains(&n.text.as_str());
                if listed && ui.button(self.lang.t("Show the Files")).clicked() {
                    self.dialog = Some(Dialog::NotAdded);
                }
                if n.text == crate::app::HIDDEN && ui.button(self.lang.t("Clear the Search")).clicked() {
                    self.act(Action::ClearSearchAndGo);
                }
                ui.add(egui::Label::new(egui::RichText::new(text).color(color)).truncate());
                return;
            }
            let progress = if let Some((done, of)) = self.engine.import_progress() {
                self.lang.f2("Adding files: {} of {}", done, of)
            } else if let Some((found, read)) = self.engine.scan_progress() {
                self.lang.f2("Looking at the music folder: {} files, {} read", found, read)
            } else if let Some((done, of)) = self.engine.find_progress() {
                self.lang.f2("Looking for songs on the service: {} of {}", done, of)
            } else if let Some(p) = self.engine.cover_progress().filter(|p| p.waiting > 0) {
                let found = self.lang.f2("{} found, {} without one", p.found, p.missing);
                let mut line =
                    format!("{} ({found})", self.lang.f("Looking for covers on the web: {} albums to go", p.waiting));
                if let Some(why) = &p.failure {
                    line.push_str(" · ");
                    line.push_str(&self.lang.f("The last request failed: {}", why));
                }
                line
            } else if self.engine.sign_in_page.is_some() {
                self.lang.t("Waiting for the sign-in in the browser…").to_owned()
            } else {
                String::new()
            };
            // A look-up that failed with nothing left to do is said without a spinner.
            if progress.is_empty()
                && let Some(why) = self.engine.cover_progress().and_then(|p| p.failure)
            {
                let line = self.lang.f("The last request failed: {}", &why);
                ui.label(egui::RichText::new(line).color(t.weak));
                return;
            }
            if !progress.is_empty() {
                crate::software::spinner(ui);
                ui.label(progress);
                if self.engine.import_progress().is_some() && ui.button(self.lang.t("Stop")).clicked() {
                    self.cmd(Command::ImportStop);
                }
                return;
            }
            let summary = self.summary();
            ui.with_layout(Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                ui.label(egui::RichText::new(summary).color(t.weak).size(13.0));
            });
        });
        ui.ctx().accesskit_node_builder(ui.scope_id(), |b| b.set_live(egui::accesskit::Live::Polite));
    }

    /// Songs, playing time and size of the library.
    fn summary(&self) -> String {
        let Some(lib) = self.engine.library() else { return String::new() };
        let (mut n, mut ms, mut size) = (0usize, 0u64, 0u64);
        for t in lib.tracks() {
            n += 1;
            ms = ms.saturating_add(t.info.duration_ms);
            size = size.saturating_add(t.info.size);
        }
        if n == 0 {
            return String::new();
        }
        let mut parts = vec![self.lang.n(n, "{} song", "{} songs"), self.long_time(ms)];
        let mb = size as f64 / 1_000_000.0;
        let text = if mb >= 1000.0 { format!("{:.1} GB", mb / 1000.0) } else { format!("{mb:.0} MB") };
        parts.push(if self.lang.code() == "it" { text.replace('.', ",") } else { text });
        let others = lib.devices_known().saturating_sub(1);
        if others > 0 {
            parts.push(self.lang.n(others, "shared with {} computer", "shared with {} computers"));
        }
        if self.demo {
            parts.push(self.lang.t("Demonstration library").to_owned());
        }
        parts.join(" · ")
    }

    pub(crate) fn long_time(&self, ms: u64) -> String {
        let minutes = ms / 60_000;
        if minutes >= 60 * 24 {
            let days = minutes as f64 / 1440.0;
            let text = format!("{days:.1}");
            self.lang.f("{} days", if self.lang.code() == "it" { text.replace('.', ",") } else { text })
        } else if minutes >= 60 {
            self.lang.f2("{} h {} min", minutes / 60, minutes % 60)
        } else {
            self.lang.f("{} min", minutes.max(1))
        }
    }

    pub(crate) fn queue_panel(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        ui.horizontal(|ui| {
            ui.heading(self.lang.t("Play queue"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::button(ui, Icon::Close, 22.0, self.lang.t("Close the queue"), t.text).clicked() {
                    self.show_queue = false;
                }
                if ui.button(self.lang.t("Clear")).clicked() {
                    self.cmd(Command::QueueClear);
                }
            });
        });
        if let Some(id) = self.engine.mix().map(str::to_owned) {
            let name = self.engine.library().and_then(|l| l.playlist(&id)).map(|p| p.name.clone()).unwrap_or_default();
            ui.horizontal_wrapped(|ui| {
                ui.label(self.lang.f("Adding songs from {}", &name));
                if ui.button(self.lang.t("Stop Adding Songs")).clicked() {
                    self.cmd(Command::MixStop);
                    // The line goes away; this says why, also to a screen reader.
                    self.tell("No more songs are added to the queue.");
                }
            });
        }
        ui.separator();
        let pos = self.engine.queue.position();
        let items = self.engine.queue.items().to_vec();
        if items.len() <= pos + 1 {
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(self.lang.t("Nothing is waiting. Right-click a song to add it.")).color(t.weak),
            );
        }
        let start = pos.saturating_sub(5);
        let count = items.len().saturating_sub(start);
        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if self.to_queue {
            let step = 44.0 + ui.spacing().item_spacing.y;
            area = area.vertical_scroll_offset(pos.saturating_sub(start) as f32 * step);
        }
        area.show_rows(ui, 44.0, count, |ui, range| {
            for i in range {
                let i = i + start;
                let Some(item) = items.get(i) else { continue };
                let meta = self.engine.meta(item);
                ui.push_id(i, |ui| self.queue_row(ui, i, pos, item, &meta));
            }
        });
    }

    /// The lyrics of the song that is playing, read from its file.
    pub(crate) fn lyrics_panel(&mut self, ui: &mut Ui) {
        let t = tokens(ui);
        ui.horizontal(|ui| {
            ui.heading(self.lang.t("Lyrics"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::button(ui, Icon::Close, 22.0, self.lang.t("Close the lyrics"), t.text).clicked() {
                    self.show_lyrics = false;
                }
            });
        });
        ui.separator();
        let now = self.engine.now();
        let id = match &now.item {
            Some(musiccraft_library::Item { source: musiccraft_library::Source::Local, id, .. }) => id.clone(),
            _ => {
                self.lyrics = None;
                ui.add_space(12.0);
                let text = self.lang.t("The lyrics of the song that is playing appear here.");
                ui.label(egui::RichText::new(text).color(t.weak));
                return;
            }
        };
        let revision = self.engine.library().map_or(0, musiccraft_library::Library::revision);
        let fresh = self.lyrics.as_ref().is_some_and(|(i, r, _)| *i == id && *r == revision);
        if !fresh {
            let read = match self.engine.library() {
                Some(lib) => {
                    let timed = lib.timed_lyrics(&id).unwrap_or_default();
                    match lib.lyrics(&id) {
                        Ok(plain) => Ok(crate::app::Lyrics { plain, timed }),
                        // Timed lyrics beside a file show even when its tags cannot be read.
                        Err(_) if !timed.is_empty() => Ok(crate::app::Lyrics { plain: String::new(), timed }),
                        Err(e) => Err(e.to_string()),
                    }
                }
                None => Err(String::new()),
            };
            self.lyrics = Some((id.clone(), revision, read));
            self.lyrics_line = None;
        }
        ui.label(egui::RichText::new(format!("{} — {}", now.meta.title, now.meta.artist)).strong());
        ui.add_space(6.0);
        let read = self.lyrics.as_ref().map(|(_, _, r)| r.clone()).unwrap_or_else(|| Ok(Default::default()));
        match read {
            Ok(words) if !words.timed.is_empty() => self.timed_lyrics(ui, &words.timed, now.position_ms),
            Ok(crate::app::Lyrics { plain: words, .. }) if !words.is_empty() => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.add(egui::Label::new(words).wrap());
                });
            }
            Ok(_) => {
                let text = self.lang.t("This song's file has no lyrics.");
                ui.label(egui::RichText::new(text).color(t.weak));
                if ui.button(self.lang.t("Add Lyrics…")).clicked() {
                    let dialog = self.info_dialog(std::slice::from_ref(&id));
                    self.act(Action::Open(dialog));
                }
            }
            Err(e) => {
                ui.label(egui::RichText::new(self.lang.f("The lyrics could not be read: {}", e)).color(t.weak));
            }
        }
    }

    /// Timed lyrics: the line being sung stands out and stays in view, and a click on a line
    /// goes to that point of the song.
    fn timed_lyrics(&mut self, ui: &mut Ui, lines: &[musiccraft_library::lrc::Line], position: u64) {
        let t = tokens(ui);
        let current = musiccraft_library::lrc::current(lines, position);
        let moved = current != self.lyrics_line;
        self.lyrics_line = current;
        let mut seek = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (i, line) in lines.iter().enumerate() {
                let now = Some(i) == current;
                // An empty line is a pause: it keeps its place, so the timing stays readable.
                let words = if line.text.is_empty() { "♪" } else { line.text.as_str() };
                let text = if now {
                    egui::RichText::new(words).strong().color(t.text)
                } else {
                    egui::RichText::new(words).color(t.weak)
                };
                let r = ui.add(egui::Button::selectable(now, text).frame_when_inactive(false));
                let r = r.on_hover_text(self.lang.t("Play from this line"));
                if now && moved {
                    r.scroll_to_me(Some(Align::Center));
                }
                if r.clicked() {
                    seek = Some(line.ms);
                }
            }
        });
        if let Some(ms) = seek {
            self.cmd(Command::Seek { ms });
        }
    }

    fn queue_row(
        &mut self,
        ui: &mut Ui,
        i: usize,
        pos: usize,
        item: &musiccraft_library::Item,
        meta: &musiccraft_library::Meta,
    ) {
        let t = tokens(ui);
        let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
        let current = i == pos;
        if current && std::mem::take(&mut self.to_queue) {
            r.request_focus();
        }
        let state = if current { self.lang.t("playing") } else { "" };
        let stars = match item.source {
            musiccraft_library::Source::Local => {
                self.engine.library().and_then(|l| l.track(&item.id)).map_or(0, |t| t.rating)
            }
            _ => 0,
        };
        let label = self.with_stars(format!("{}, {}", meta.title, meta.artist), stars);
        r.widget_info(|| egui::WidgetInfo::selected(egui::Role::ListItem, true, current, format!("{label} {state}")));
        if r.hovered() {
            ui.painter().rect_filled(rect, 5.0, t.row_hover);
        }
        if r.has_focus() {
            ui.painter().rect_stroke(rect, 5.0, ui.visuals().widgets.active.bg_stroke, egui::StrokeKind::Inside);
        }
        let art = Rect::from_min_size(rect.min + vec2(2.0, 4.0), Vec2::splat(36.0));
        let dark = ui.visuals().dark_mode;
        match self.texture(ui.ctx(), item, meta) {
            Some(id) => picture(ui, id, art),
            None => icons::blank_cover(ui.painter(), art, &meta.album, dark),
        }
        let buttons = if i > pos && (r.hovered() || r.has_focus()) { 78.0 } else { 0.0 };
        let text = Rect::from_min_max(pos2(art.right() + 2.0, rect.top()), pos2(rect.right() - buttons, rect.bottom()));
        let half =
            |n: f32| Rect::from_min_size(pos2(text.left(), text.top() + 4.0 + n * 18.0), vec2(text.width(), 18.0));
        let color = match (current, i < pos) {
            (true, _) => t.accent,
            (_, true) => t.weak,
            _ => t.text,
        };
        cell_text(ui, half(0.0), &meta.title, color, false, 14.0);
        let line = half(1.0);
        let room = line.width() > TITLE_ROOM + 64.0;
        let used = if room { small_stars(ui, line.right() - 4.0, line.center().y, stars, t.star) } else { 0.0 };
        let line = Rect::from_min_max(line.min, pos2(line.right() - used, line.bottom()));
        cell_text(ui, line, &meta.artist, t.weak, false, 12.5);
        if r.double_clicked() || (r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
            self.cmd(Command::QueueGo { index: i });
        }
        let name = self.lang.t("Play queue");
        r.context_menu(|ui| {
            ui.label(egui::RichText::new(name).color(t.weak));
            if ui.button(self.lang.t("Play now")).clicked() {
                self.cmd(Command::QueueGo { index: i });
            }
            ui.add_enabled_ui(i > pos, |ui| {
                if ui.button(self.lang.t("Earlier")).clicked() {
                    self.cmd(Command::QueueShift { index: i, later: false });
                }
                if ui.button(self.lang.t("Later")).clicked() {
                    self.cmd(Command::QueueShift { index: i, later: true });
                }
                if ui.button(self.lang.t("Remove")).clicked() {
                    self.cmd(Command::QueueRemove { index: i });
                }
            });
            // A file opened from the system joins the library only when asked.
            if item.source == musiccraft_library::Source::File {
                ui.separator();
                if ui.button(self.lang.t("Add to Library")).clicked() {
                    self.cmd(Command::LibraryAdd { items: vec![item.clone()] });
                }
            }
        });
        if buttons > 0.0 {
            let at = Rect::from_min_max(pos2(rect.right() - buttons, rect.top()), rect.max);
            place(ui, UiBuilder::new().max_rect(at).layout(Layout::left_to_right(Align::Center)), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if icons::button(ui, Icon::Up, 20.0, self.lang.t("Earlier"), t.text).clicked() {
                    self.cmd(Command::QueueShift { index: i, later: false });
                }
                if icons::button(ui, Icon::Down, 20.0, self.lang.t("Later"), t.text).clicked() {
                    self.cmd(Command::QueueShift { index: i, later: true });
                }
                if icons::button(ui, Icon::Close, 20.0, self.lang.t("Remove"), t.text).clicked() {
                    self.cmd(Command::QueueRemove { index: i });
                }
            });
        }
    }
}

/// Draws a picture with slightly rounded corners, filling `rect`.
pub fn picture(ui: &Ui, id: egui::TextureId, rect: Rect) {
    egui::Image::new((id, rect.size())).corner_radius(4).paint_at(ui, rect);
}

fn centered(ui: &Ui, rect: Rect, text: &str, color: egui::Color32, size: f32) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat::simple(egui::FontId::proportional(size), color),
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width());
    let g = ui.painter().layout_job(job);
    ui.painter().galley(rect.center() - g.size() / 2.0, g, color);
}
