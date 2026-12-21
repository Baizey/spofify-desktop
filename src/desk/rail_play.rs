//! A double-click can arrive while the first click's playlist is still loading.
use super::*;

pub(super) struct Request {
    id: String,
    revision: u64,
    mode: u64,
    online: Option<Status>,
}

impl Browser {
    pub(super) fn play_from_rail(
        &mut self,
        access: &Access,
        row: &pages::Row,
        mode: u64,
        observed: Status,
    ) {
        let Some(meta) = playlist_list_target(row) else {
            return;
        };
        let route = Route::Playlist(meta.id.clone());
        if self.route != route {
            self.visit(Navigation::Section(route));
        }
        // A rules playlist may have no row selection until its last part arrives.
        // Offline, only the detail's verified downloads determine playability.
        if !access.local() && !meta.capabilities.play {
            return;
        }
        self.rail_play = Some(Request {
            id: meta.id.clone(),
            revision: meta.revision,
            mode,
            online: (!access.local()).then_some(observed),
        });
        self.finish_rail_play();
    }

    pub(super) fn finish_rail_play(&mut self) {
        let Some(request) = self.rail_play.take() else {
            return;
        };
        let Some(access) = &self.access else { return };
        let local = access.local();
        if self.error
            || access.epoch != self.epoch.load(Ordering::SeqCst)
            || request.mode != *access.session.network_changes().borrow()
            || request.online.is_none() != local
            || !matches!(&self.route, Route::Playlist(id) if id == &request.id)
        {
            return;
        }
        if local && self.busy || !self.personal_ready && self.personal_due.is_some() {
            self.rail_play = Some(request);
            return;
        }
        let Some(meta) = &self.page.playlist else {
            return;
        };
        if meta.id != request.id
            || meta.revision != request.revision
            || self.page.local_audio != local
            || !playlist_detail_actions(
                &self.route,
                &self.page,
                PinState::Absent,
                self.personal_ready,
            )
            .play
        {
            return;
        }
        if let Some(before) = request.online
            && !access
                .personal
                .admits_playlist_play(before, &request.id, request.revision)
        {
            return;
        }
        // Use the header's collection selection or its verified local queue, never
        // a particular track, and consume the request before dispatching it.
        self.handle_input(Input {
            epoch: access.epoch,
            generation: self.generation,
            intent: Intent::Page("play".into(), String::new()),
            playlist_position: None,
            catalog_position: None,
            title_origin: None,
        });
    }
}

#[cfg(test)]
#[tokio::test]
async fn sidebar_play_waits_for_the_clicked_revision_and_plays_the_collection_once() {
    use crate::{
        api::library::WireManualEntry,
        personal::{Part, PersonalUpdate},
    };
    use serde_json::json;

    for revision in [1, 2] {
        let (hub, mut desk) = super::tests::sidebar_fixture(Route::Appearance);
        let token = rail::fixture_revision(&desk.browser);
        let click = |op: &str| Input {
            epoch: 7,
            generation: 0, // The first click can replace the content before the second.
            intent: Intent::Rail {
                id: "mix".into(),
                revision: token.clone(),
                op: op.into(),
            },
            playlist_position: None,
            catalog_position: None,
            title_origin: None,
        };
        desk.browser.input(click("open"));
        assert!(matches!(desk.command(), Some(Command::Personal { .. })));
        desk.browser.input(click("play"));
        assert!(desk.command().is_none());

        let mut summary = hub
            .access()
            .read(|_, r| r.live_summary("mix").unwrap().clone());
        summary.revision = revision;
        let rows = (0..3)
            .map(|i| {
                serde_json::from_value::<WireManualEntry>(json!({
                    "id":format!("o1_{i}"),"position":i,
                    "track":{"kind":"track","id":"song","name":"Song","artists":[],
                        "hasAudio":i != 0,"coverage":{"tracks":1,"inLibrary":1,"albums":1}}
                }))
                .unwrap()
                .project_scoped(summary.kind)
                .unwrap()
            })
            .collect();
        let definition = serde_json::from_value(json!({
            "version":1,"sources":[{"kind":"allSaved","slotId":"songs"}],
            "duplicates":"keep","sort":"sourceOrder"
        }))
        .unwrap();
        hub.receive(
            7,
            17,
            PersonalUpdate::Part(Part {
                summary,
                definition: Some(definition),
                token: "ready".into(),
                offset: 0,
                rows,
                more: false,
            }),
        )
        .unwrap();
        desk.personal_changed();
        desk.personal_changed();
        if revision == 1 {
            let Some(Command::Scoped(7, command)) = desk.command() else {
                panic!("expected scoped playback")
            };
            assert!(
                matches!(*command, Command::PlaylistPlay { revision: 1, action: player::Action::Play {
                selection: player::Selection::Collection { context }, shuffle: false,
            }, .. } if context.kind == "derived" && context.id == "mix")
            );
        }
        assert!(desk.command().is_none());
    }
}
