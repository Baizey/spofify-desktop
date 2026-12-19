//! The sidebar is an account projection, independent of the current content page.
use super::*;
use crate::{RailDestination, RailPlaylist};

struct Organization {
    scope: String,
    undo: bool,
    entries: Vec<rail_layout::Entry>,
    folders: Vec<rail_layout::Folder>,
}

#[derive(Default)]
struct Sidebar {
    page: Page,
    online: bool,
    authority: String,
    mode: u64,
    observed: Option<Status>,
}

impl Sidebar {
    fn current(access: Option<&Access>) -> Self {
        let Some(access) = access.filter(|a| a.usable()) else {
            return Self::default();
        };
        let mode = *access.session.network_changes().borrow();
        let local = access.local();
        let view = access
            .personal
            .browse_view(access.epoch, &Route::Playlists, None);
        Self {
            page: view.page.unwrap_or_default(),
            online: !local
                && view.live
                && view.status.epoch == access.epoch
                && view.status.link == Link::Ready,
            authority: format!(
                "{}:{mode}:{local}:{}:{}",
                access.epoch, view.status.generation, view.status.interruption
            ),
            mode,
            observed: Some(view.status),
        }
    }

    fn revision(&self, meta: &pages::PlaylistMetadata) -> String {
        format!("{}:{}", self.authority, meta.revision)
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

    fn ids(&self) -> Vec<String> {
        self.page
            .rows
            .iter()
            .filter_map(playlist_list_target)
            .map(|meta| meta.id.clone())
            .collect()
    }

    fn publish(
        self,
        ui: &AppWindow,
        view: &playlist_pins::View,
        access: Option<&Access>,
        layout: Organization,
    ) {
        let pins = PinDisplay::new(view, access);
        let canonical: HashMap<_, _> = self
            .page
            .rows
            .iter()
            .filter(|row| playlist_list_target(row).is_some())
            .map(|row| (row.id.as_str(), row))
            .collect();
        let editable = !layout.scope.is_empty();
        ui.set_rail_can_create(self.online);
        ui.set_rail_count(canonical.len() as i32);
        ui.set_rail_undo(layout.undo);
        let paths: HashMap<_, _> = layout
            .folders
            .iter()
            .map(|f| (f.key.as_str(), f.path.as_str()))
            .collect();
        let displayed = ui.get_rail_playlists();
        let reuse = displayed.row_count() == layout.entries.len()
            && displayed
                .iter()
                .zip(&layout.entries)
                .all(|(item, row)| item.key == row.key && item.depth == row.depth as i32);
        let mut rows = Vec::new();
        for (index, entry) in layout.entries.iter().enumerate() {
            let mut item = RailPlaylist {
                key: entry.key.as_str().into(),
                depth: entry.depth as i32,
                ..Default::default()
            };
            let mut actions = if entry.id.is_empty() {
                item.folder = true;
                item.title = entry.name.as_str().into();
                item.count = entry.count.to_string().into();
                item.expanded = entry.open;
                item.contains_active = entry.selected;
                item.folder_path = paths[entry.key.as_str()].into();
                if editable {
                    vec!["subfolder", "rename-folder"]
                } else {
                    Vec::new()
                }
            } else {
                let row = canonical[entry.id.as_str()];
                let pin = pins.row(row);
                item.id = row.id.as_str().into();
                item.revision = self.revision(playlist_list_target(row).unwrap()).into();
                item.title = row.title.as_str().into();
                item.count = row.subtitle.as_str().into();
                item.offline = playlist_list_offline(pin);
                self.actions(row, pin.is_some())
            };
            if editable {
                actions.extend(["reorder", "move-to"]);
                if item.folder {
                    actions.push("dissolve");
                }
            }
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
        if ui.get_rail_scope() != layout.scope {
            let destinations = std::iter::once(RailDestination {
                title: "Playlists".into(),
                ..Default::default()
            })
            .chain(layout.folders.into_iter().map(|folder| RailDestination {
                key: folder.key.into(),
                title: folder.title.into(),
                parent: folder.path.into(),
            }))
            .collect::<Vec<_>>();
            ui.set_rail_destinations(ModelRc::new(VecModel::from(destinations)));
            ui.set_rail_scope(layout.scope.into());
        }
    }
}

#[cfg(test)]
pub(super) fn fixture_revision(browser: &Browser) -> String {
    let sidebar = Sidebar::current(browser.access.as_ref());
    sidebar.revision(playlist_list_target(&sidebar.page.rows[0]).unwrap())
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

    pub(super) fn rail_selection(&self) -> Option<&str> {
        match &self.route {
            Route::Playlist(id) => Some(id),
            _ => None,
        }
    }

    fn layout_scope(&self) -> String {
        match self
            .access
            .as_ref()
            .filter(|a| a.usable() && self.layout.ready())
        {
            Some(a) => format!("{}:{}", a.epoch, self.layout_version),
            None => String::new(),
        }
    }

    pub(super) fn layout_changed(&mut self, result: Result<(), &'static str>) {
        self.layout_version = self.layout_version.wrapping_add(1);
        self.refresh_rail();
        if let Err(message) = result {
            self.message = message.into();
            self.error = true;
            self.render(false);
        }
    }

    pub(super) fn organize(&mut self, access: &Access, scope: String, edit: rail_layout::Edit) {
        if scope.is_empty() || scope != self.layout_scope() {
            return;
        }
        let ids = Sidebar::current(Some(access)).ids();
        let result = self.layout.edit(&ids, edit);
        self.layout_changed(result);
    }

    pub(super) fn refresh_rail(&self) {
        let access = self.access.clone();
        let sidebar = Sidebar::current(access.as_ref());
        let pins = self.pin_view.clone();
        let layout = Organization {
            entries: self.layout.visible(&sidebar.ids(), self.rail_selection()),
            folders: self.layout.folders(),
            scope: self.layout_scope(),
            undo: self.layout.can_undo(),
        };
        self.scoped_ui(move |ui| sidebar.publish(&ui, &pins, access.as_ref(), layout));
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
        if op == "play" {
            if let Some(observed) = sidebar.observed {
                self.play_from_rail(access, row, sidebar.mode, observed);
            }
            return;
        }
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
