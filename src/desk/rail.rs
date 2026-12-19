//! The sidebar is an account projection, independent of the current content page.
use super::*;
use crate::RailPlaylist;

#[derive(Default)]
struct Sidebar {
    page: Page,
    online: bool,
    epoch: u64,
}

impl Sidebar {
    fn current(access: Option<&Access>) -> Self {
        let Some(access) = access.filter(|a| a.usable()) else {
            return Self::default();
        };
        let view = access
            .personal
            .browse_view(access.epoch, &Route::Playlists, None);
        Self {
            page: view.page.unwrap_or_default(),
            online: !access.local()
                && view.live
                && view.status.epoch == access.epoch
                && view.status.link == Link::Ready,
            epoch: access.epoch,
        }
    }

    fn revision(&self, meta: &pages::PlaylistMetadata) -> String {
        format!("{}:{}", self.epoch, meta.revision)
    }

    fn resolve(&self, id: &str, revision: &str) -> Option<&pages::Row> {
        self.page.rows.iter().find(|row| {
            row.id == id
                && playlist_list_target(row).is_some_and(|meta| self.revision(meta) == revision)
        })
    }

    fn actions(&self, row: &pages::Row, pinned: bool) -> Vec<&'static str> {
        row_actions(&self.page, row, !self.online, self.online, pinned)
    }

    fn publish(self, ui: &AppWindow, view: &playlist_pins::View, access: Option<&Access>) {
        let pins = PinDisplay::new(view, access);
        ui.set_rail_can_create(self.online);
        let displayed = ui.get_rail_playlists();
        let reuse = displayed.row_count() == self.page.rows.len()
            && displayed
                .iter()
                .zip(&self.page.rows)
                .all(|(item, row)| item.id == row.id);
        let mut rows = Vec::new();
        for (index, row) in self.page.rows.iter().enumerate() {
            let Some(meta) = playlist_list_target(row) else {
                continue;
            };
            let pin = pins.row(row);
            let actions = self.actions(row, pin.is_some());
            let mut item = RailPlaylist {
                id: row.id.as_str().into(),
                revision: self.revision(meta).into(),
                title: row.title.as_str().into(),
                count: row.subtitle.as_str().into(),
                offline: playlist_list_offline(pin),
                ..Default::default()
            };
            // Preserve focus, scroll and open menus when only download progress changes.
            if reuse && let Some(previous) = displayed.row_data(index) {
                item.actions = if previous.actions.iter().eq(actions.iter().copied()) {
                    previous.actions.clone()
                } else {
                    strings(actions)
                };
                if previous != item {
                    displayed.set_row_data(index, item);
                }
            } else {
                item.actions = strings(actions);
                rows.push(item);
            }
        }
        if !reuse {
            ui.set_rail_playlists(ModelRc::new(VecModel::from(rows)));
        }
    }
}

impl Browser {
    // The account has a single watched detail. Reserve it for an explicit Save
    // until the verified rows arrive or the bounded read fails, just as for
    // the local write that follows. Editor opens remain cancellable.
    pub(super) fn saving_from_rail(&self) -> bool {
        self.row_editor
            .as_ref()
            .is_some_and(|request| request.op == "pin-playlist")
    }

    pub(super) fn refresh_rail(&self) {
        let access = self.access.clone();
        let sidebar = Sidebar::current(access.as_ref());
        let pins = self.pin_view.clone();
        self.scoped_ui(move |ui| sidebar.publish(&ui, &pins, access.as_ref()));
    }

    pub(super) fn create_from_rail(&mut self, access: &Access, op: &str, value: &str) {
        if !matches!(op, "new-manual" | "new-rules") || !Sidebar::current(Some(access)).online {
            self.scoped_ui(|ui| ui.set_form_error("The account library is offline.".into()));
            return;
        }
        if value.len() > 48 * 1024 {
            self.scoped_ui(|ui| {
                ui.set_form_error("The playlist description or rules are too long.".into())
            });
            return;
        }
        // Unlike the picker's Create command, + never adds a track from the page behind it.
        match actions::mutation(&Route::Playlists, &Page::default(), op, None, value) {
            Ok(mutation) => {
                self.cancel();
                self.row_editor = None;
                self.personal_mutation(access, mutation, op);
            }
            Err(e) => self.scoped_ui(move |ui| ui.set_form_error(readable(&e).into())),
        }
    }

    pub(super) fn rail_action(&mut self, access: &Access, id: String, revision: &str, op: &str) {
        let sidebar = Sidebar::current(Some(access));
        let Some(row) = sidebar.resolve(&id, revision) else {
            return;
        };
        let destination = Navigation::Section(Route::Playlist(id));
        if op == "open" {
            self.visit(destination);
            return;
        }
        let pins = PinDisplay::new(&self.pin_view, Some(access));
        let pin = pins.row(row);
        if !sidebar.actions(row, pin.is_some()).contains(&op) {
            return;
        }
        if op == "queue" {
            if let Some(selection) = row.playback.clone() {
                self.playback(Command::Playback(player::Action::Enqueue {
                    selection: selection.into(),
                }));
            }
            return;
        }
        if let Some(pin) = pin.filter(|_| op == "unpin-playlist") {
            let target = pin.target.clone();
            self.visit(destination);
            self.change_pin(access.clone(), target, false);
            return;
        }
        // A summary is enough to request the detail, never to authorize a write.
        if let Some(request) = RowEditor::select(row, op) {
            self.visit(destination);
            if request.op == "rules"
                && !request.ready(&self.page, self.personal_ready)
                && self.personal_due.is_none()
            {
                self.personal_due = Some(tokio::time::Instant::now() + PERSONAL_READ_TIMEOUT);
            }
            if request.ready(&self.page, self.personal_ready) || self.personal_due.is_some() {
                self.row_editor = Some(request);
                self.finish_row_editor();
                if self.saving_from_rail() {
                    self.render(false);
                }
            }
        }
    }
}
