//! The sidebar is an account projection, independent of the current content page.
use super::*;
use crate::RailPlaylist;

struct Organization {
    scope: String,
    undo: bool,
    entries: Vec<rail_layout::Entry>,
    editable: bool,
    custom: bool,
    order: rail_layout::Order,
}

#[derive(Default)]
struct Sidebar {
    page: Page,
    online: bool,
    authority: String,
    mode: u64,
    observed: Option<Status>,
    shared: rail_layout::Shared,
    played: HashMap<String, u64>,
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
        let online = !local
            && view.live
            && view.status.epoch == access.epoch
            && view.status.link == Link::Ready;
        Self {
            page: view.page.unwrap_or_default(),
            online,
            shared: rail_layout::Shared::new(
                view.layout,
                view.status,
                mode,
                view.snapshot_serial,
                online,
            ),
            played: view.playlist_played_at,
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

    fn actions(&self, row: &pages::Row, pinned: PinState) -> Vec<&'static str> {
        row_actions(&self.page, row, !self.online, self.online, pinned)
    }

    fn library(&self, pins: &PinDisplay<'_>) -> rail_layout::Library {
        rail_layout::Library::new(self.page.rows.iter().filter_map(|row| {
            let meta = playlist_list_target(row)?;
            Some(rail_layout::Item {
                id: meta.id.clone(),
                name: meta.name.clone(),
                played_at: self.played.get(&meta.id).copied().unwrap_or_default(),
                saved: playlist_list_offline(pins.row(row)).mark == PlaylistOfflineMark::Saved,
                rules: meta.kind == PlaylistKind::Derived,
            })
        }))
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
        ui.set_rail_account(
            access
                .map_or_else(String::new, |a| a.epoch.to_string())
                .into(),
        );
        ui.set_rail_editable(layout.editable);
        ui.set_rail_order(layout.order.label().into());
        ui.set_rail_can_create(self.online);
        ui.set_rail_count(canonical.len() as i32);
        ui.set_rail_undo(layout.undo);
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
                if layout.editable {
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
                self.actions(row, PinState::of(pin))
            };
            if layout.editable {
                if layout.custom {
                    actions.push("reorder");
                }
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
        ui.set_rail_scope(layout.scope.into());
    }
}

#[cfg(test)]
#[tokio::test]
async fn rail_layout_admission_tracks_live_revision_without_navigating_or_watching_detail() {
    use crate::personal::{Change, PersonalUpdate};
    let (hub, mut desk) = super::tests::sidebar_fixture(Route::Appearance);
    desk.browser.layout = rail_layout::Layout::fixture();
    let access = desk.browser.access.clone().unwrap();
    let scope = || Sidebar::current(Some(&access));
    let first = desk.browser.layout_scope(&scope());
    let edit = || rail_layout::Edit::Create {
        parent: String::new(),
        name: "  Road trips  ".into(),
    };
    desk.browser.organize(&access, first.clone(), edit());
    let Some(Command::Personal {
        epoch: 7,
        generation: 17,
        command: PersonalCommand::SetPlaylistLayout { mut layout },
    }) = desk.command()
    else {
        panic!("expected a scoped create-only command");
    };
    assert_eq!(layout.revision, 0);
    assert_eq!(layout.rows[0].name.as_deref(), Some("Road trips"));
    assert!(!desk.browser.writing);
    // A periodic account refresh can arrive between admission and the change.
    let snapshot = access.personal.read(|_, r| r.snapshot().unwrap().clone());
    hub.receive(7, 17, PersonalUpdate::Snapshot(snapshot))
        .unwrap();
    desk.browser.refresh_rail();
    assert!(!desk.browser.layout.editable(&scope().shared));
    layout.revision += 1;
    hub.receive(
        7,
        17,
        PersonalUpdate::Change(Change {
            layout: Some(layout.clone()),
            ..Default::default()
        }),
    )
    .unwrap();
    desk.browser.refresh_rail();
    let current = scope();
    assert_eq!(current.shared.layout, layout);
    assert!(desk.browser.layout.can_undo(&current.shared));
    let pins = PinDisplay::new(&desk.browser.pin_view, Some(&access));
    let rows = desk
        .browser
        .layout
        .visible(&current.shared, &current.library(&pins), None);
    assert_eq!(rows[0].key, layout.rows[0].key);
    assert!(rows[0].open);
    desk.browser.organize(&access, first, edit());
    hub.disconnect(7, 17);
    let offline = scope();
    assert_eq!(offline.shared.layout, layout);
    let stale = desk.browser.layout_scope(&offline);
    desk.browser.organize(&access, stale, edit());
    assert_eq!(*desk.route(), Route::Appearance);
    assert!(desk.command().is_none());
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

    fn layout_scope(&self, sidebar: &Sidebar) -> String {
        if sidebar.observed.is_none() || !self.layout.ready() {
            return String::new();
        }
        format!(
            "{}:{}:{}",
            sidebar.authority, sidebar.shared.layout.revision, self.layout_version
        )
    }

    pub(super) fn layout_changed(&mut self, result: Result<(), &'static str>) {
        self.refresh_rail();
        if let Err(message) = result {
            self.message = message.into();
            self.error = true;
            self.render(false);
        }
    }

    pub(super) fn organize(&mut self, access: &Access, scope: String, edit: rail_layout::Edit) {
        let sidebar = Sidebar::current(Some(access));
        // Text input can outrun UI publication. It is local to this account,
        // while a structural operation must refer to the exact displayed CAS.
        let current = if matches!(edit, rail_layout::Edit::Filter { .. }) {
            scope.starts_with(&format!("{}:", access.epoch))
        } else {
            !scope.is_empty() && scope == self.layout_scope(&sidebar)
        };
        if !current {
            return;
        }
        let library = sidebar.library(&PinDisplay::new(&self.pin_view, Some(access)));
        let result = self
            .layout
            .edit(&sidebar.shared, &library, edit, &self.engine);
        self.layout_version = self.layout_version.wrapping_add(1);
        self.layout_changed(result);
    }

    pub(super) fn refresh_rail(&mut self) {
        let access = self.access.clone();
        let sidebar = Sidebar::current(access.as_ref());
        let pins = self.pin_view.clone();
        let library = sidebar.library(&PinDisplay::new(&pins, access.as_ref()));
        if let Err(message) = self.layout.refresh(&sidebar.shared, &library, &self.engine) {
            self.message = message.into();
            self.error = true;
            self.render(false);
        }
        let layout = Organization {
            entries: if sidebar.observed.is_some() {
                self.layout
                    .visible(&sidebar.shared, &library, self.rail_selection())
            } else {
                Vec::new()
            },
            scope: self.layout_scope(&sidebar),
            undo: self.layout.can_undo(&sidebar.shared),
            editable: self.layout.editable(&sidebar.shared),
            custom: self.layout.custom(),
            order: self.layout.order(),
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
        if !sidebar.actions(row, PinState::of(pin)).contains(&op) {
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
        if let Some(pin) = pin.filter(|_| matches!(op, "unpin-playlist" | "undo-pin")) {
            self.update_pin(access, pin, op);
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
