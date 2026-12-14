//! Read-only rule editor queries. A single worker owns independent, latest-only
//! streams for name resolution, type-ahead and preview. Cursors stay here.
//! A preview never grants playback or joins the saved playlist replica.

use crate::{
    AppWindow,
    api::{
        ApiError,
        catalog::{CatalogItem, CatalogKind},
        library::{PlaylistKind, RuleDefinition, RulePredicate},
    },
    pages,
    personal_bridge::Link,
    presentation::{AccessRx, Account, Worker, scope_changed},
};
use futures_util::{StreamExt, stream};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, watch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub kind: &'static str,
    pub id: String,
    pub name: String,
    pub detail: String,
}

pub(crate) enum Update {
    Names(Vec<Choice>),
    Preview {
        tracks: Vec<CatalogItem>,
        total: u64,
        append: bool,
        more: bool,
    },
    Search {
        choices: Vec<Choice>,
        append: bool,
        more: bool,
    },
    Error {
        kind: &'static str,
        message: &'static str,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Requests(Option<Rc<Editor>>);

type Channel = watch::Sender<Option<Arc<Job>>>;

struct Editor {
    access: AccessRx,
    account: RefCell<Option<Account>>,
    names: Channel,
    preview: Channel,
    search: Channel,
    _worker: Worker,
}

struct Job {
    account: Account,
    revision: i32,
    query: Query,
    ready: AtomicBool,
    next: Notify,
}

enum Query {
    Names(RuleDefinition),
    Preview(Option<(String, u64)>, RuleDefinition),
    Search(CatalogKind, String),
}

impl Query {
    fn kind(&self) -> &'static str {
        match self {
            Self::Names(_) => "names",
            Self::Preview(..) => "preview",
            Self::Search(kind, _) => kind.singular(),
        }
    }
}

impl Editor {
    fn start(&self, channel: &Channel, revision: i32, query: Query) {
        let job = self.account.borrow().clone().map(|account| {
            Arc::new(Job {
                account,
                revision,
                query,
                ready: AtomicBool::new(false),
                next: Notify::new(),
            })
        });
        channel.send_replace(job);
    }
}

impl Requests {
    pub(crate) fn open(&self, revision: i32, definition: &RuleDefinition) {
        let Some(editor) = &self.0 else { return };
        self.clear();
        // Pin the owner at the moment the draft is opened. Never issue an old
        // draft's request as the next user, even if they log in mid-edit.
        editor
            .account
            .replace(Account::current(&editor.access).filter(|a| !a.offline));
        editor.start(&editor.names, revision, Query::Names(definition.clone()));
    }

    pub(crate) fn preview(
        &self,
        revision: i32,
        target: Option<(String, u64)>,
        definition: RuleDefinition,
    ) {
        if let Some(editor) = &self.0 {
            editor.start(
                &editor.preview,
                revision,
                Query::Preview(target, definition),
            );
        }
    }

    pub(crate) fn search(&self, revision: i32, kind: &str, query: &str) {
        let Some(editor) = &self.0 else { return };
        let kind = match kind {
            "artist" => CatalogKind::Artist,
            "album" => CatalogKind::Album,
            _ => {
                editor.search.send_replace(None);
                return;
            }
        };
        editor.start(
            &editor.search,
            revision,
            Query::Search(kind, query.trim().into()),
        );
    }

    pub(crate) fn more(&self, revision: i32, kind: &str) {
        let Some(editor) = &self.0 else { return };
        let channel = if kind == "preview" {
            &editor.preview
        } else {
            &editor.search
        };
        if let Some(job) = channel.borrow().as_ref()
            && job.revision == revision
            && job.query.kind() == kind
            && job.ready.swap(false, Ordering::AcqRel)
        {
            job.next.notify_one();
        }
    }

    pub(crate) fn clear(&self) {
        if let Some(editor) = &self.0 {
            editor.account.take();
            editor.names.send_replace(None);
            editor.preview.send_replace(None);
            editor.search.send_replace(None);
        }
    }
}

pub(crate) fn install(ui: &AppWindow, access: AccessRx, epoch: Arc<AtomicU64>) -> Requests {
    let (names, names_rx) = watch::channel(None);
    let (preview, preview_rx) = watch::channel(None);
    let (search, search_rx) = watch::channel(None);
    let dispatch = Dispatch {
        ui: ui.as_weak(),
        access: access.clone(),
        epoch,
    };
    let worker = Worker::start("desktop-playlist-rules", move || async move {
        tokio::join!(
            dispatch.run(names_rx),
            dispatch.run(preview_rx),
            dispatch.run(search_rx)
        );
    });
    Requests(Some(Rc::new(Editor {
        access,
        account: RefCell::default(),
        names,
        preview,
        search,
        _worker: worker,
    })))
}

struct Dispatch {
    ui: slint::Weak<AppWindow>,
    access: AccessRx,
    epoch: Arc<AtomicU64>,
}

type Pending = watch::Receiver<Option<Arc<Job>>>;

impl Dispatch {
    async fn run(&self, mut pending: Pending) {
        let mut access = self.access.clone();
        while pending.changed().await.is_ok() {
            let Some(job) = pending.borrow_and_update().clone() else {
                continue;
            };
            if !job.current(&self.epoch, &self.access, &pending) {
                continue;
            }
            // A receiver clone keeps its original version. A queued UI delivery
            // also sees replacement or closure before showing any stale rows.
            let mut replacement = pending.clone();
            let emit = |update| self.post(&job, &pending, update);
            tokio::select! {
                biased;
                _ = scope_changed(&mut access, Some(&job.account)) => (),
                _ = replacement.changed() => (),
                result = job.load(&self.access, &emit) => {
                    if let Err(error) = result {
                        emit(failure(job.query.kind(), error));
                    }
                }
            }
        }
    }

    fn post(&self, job: &Arc<Job>, pending: &Pending, update: Update) {
        let (owner, access, epoch, snapshot) = (
            job.clone(),
            self.access.clone(),
            self.epoch.clone(),
            pending.clone(),
        );
        let _ = self.ui.upgrade_in_event_loop(move |ui| {
            if owner.current(&epoch, &access, &snapshot) && ui.get_signed_in() {
                if matches!(
                    update,
                    Update::Preview { more: true, .. } | Update::Search { more: true, .. }
                ) {
                    owner.ready.store(true, Ordering::Release);
                }
                crate::rule_editor::receive(&ui, owner.revision, update);
            }
        });
    }
}

async fn read<T>(mut fetch: impl AsyncFnMut() -> Result<T, ApiError>) -> Result<T, ApiError> {
    for delay in [250, 1_000] {
        match fetch().await {
            Err(e) if e.can_retry_rule_read() => {
                tokio::time::sleep(Duration::from_millis(delay)).await
            }
            done => return done,
        }
    }
    fetch().await
}

impl Job {
    fn current(&self, epoch: &AtomicU64, access: &AccessRx, pending: &Pending) -> bool {
        matches!(pending.has_changed(), Ok(false))
            && epoch.load(Ordering::SeqCst) == self.account.epoch
            && self.account.matches(access)
    }

    async fn load(&self, access: &AccessRx, emit: &impl Fn(Update)) -> Result<(), ApiError> {
        if let Query::Names(definition) = &self.query {
            let playlists = access.borrow().as_ref().map(|a| a.personal.clone());
            if let Some(personal) = playlists {
                let own = personal.read(|status, replica| {
                    if status.epoch != self.account.epoch || status.link != Link::Ready {
                        return Vec::new();
                    }
                    replica
                        .snapshot()
                        .into_iter()
                        .flat_map(|s| &s.playlists)
                        .filter(|s| !s.invalid_recipe())
                        .map(|s| Choice {
                            kind: "playlist",
                            id: s.id.clone(),
                            name: label(&s.name, "Untitled playlist"),
                            detail: playlist_detail(
                                if s.kind == PlaylistKind::Derived {
                                    "Rule playlist"
                                } else {
                                    "My playlist"
                                },
                                s.track_count,
                            ),
                        })
                        .collect()
                });
                emit(Update::Names(own));
            }
            // Existing artist/album references resolve independently so a slow
            // catalog lookup cannot delay the personal or tracked choices.
            let (tracked, ()) = tokio::join!(self.tracked(emit), self.resolve(definition, emit));
            return tracked;
        }

        // Rapid changes supersede the old query before reaching the server.
        tokio::time::sleep(Duration::from_millis(220)).await;
        match &self.query {
            Query::Preview(target, definition) => {
                self.preview(
                    target.as_ref().map(|(id, r)| (id.as_str(), *r)),
                    definition,
                    emit,
                )
                .await
            }
            Query::Search(kind, query) => self.search(*kind, query, emit).await,
            Query::Names(_) => unreachable!(),
        }
    }

    async fn tracked(&self, emit: &impl Fn(Update)) -> Result<(), ApiError> {
        let mut offset = 0;
        loop {
            let page = read(async || {
                self.account
                    .api
                    .rule_sources(&self.account.session, offset)
                    .await
            })
            .await?;
            offset += page.items.len() as u32;
            let choices = page
                .items
                .into_iter()
                .filter(|s| s.track_count.is_some())
                .map(|s| Choice {
                    kind: "trackedPlaylist",
                    id: s.id,
                    name: label(&s.name, "Untitled playlist"),
                    detail: playlist_detail("Tracked playlist", s.track_count),
                })
                .collect();
            emit(Update::Names(choices));
            if offset >= page.total {
                return Ok(());
            }
        }
    }

    async fn resolve(&self, definition: &RuleDefinition, emit: &impl Fn(Update)) {
        let mut ids = HashSet::new();
        for condition in definition.include.iter().chain(&definition.exclude) {
            references(condition, &mut ids);
        }
        let mut pending = stream::iter(ids)
            .map(|(kind, id)| async move {
                read(async || {
                    self.account
                        .api
                        .catalog_detail(&self.account.session, kind, id)
                        .await
                })
                .await
            })
            .buffer_unordered(3);
        while let Some(response) = pending.next().await {
            if let Ok(detail) = response {
                emit(Update::Names(vec![catalog_choice(detail.item)]));
            }
        }
    }

    async fn preview(
        &self,
        target: Option<(&str, u64)>,
        definition: &RuleDefinition,
        emit: &impl Fn(Update),
    ) -> Result<(), ApiError> {
        let mut cursor: Option<String> = None;
        let mut previous: Option<(String, u64)> = None;
        let mut start = 0;
        let mut restarted = false;
        loop {
            let response = read(async || {
                self.account
                    .api
                    .rule_preview(&self.account.session, target, definition, cursor.as_deref())
                    .await
            })
            .await;
            let page = match response {
                Err(e) if e.status == 409 && cursor.is_some() && !restarted => {
                    // Expired or changed snapshot. Replace the list from zero
                    // once, keeping the draft's original revision guard.
                    cursor = None;
                    previous = None;
                    start = 0;
                    restarted = true;
                    continue;
                }
                other => other?,
            };
            page.check_preview(start, previous.as_ref().map(|(f, t)| (f.as_str(), *t)))?;
            let append = start != 0;
            if append {
                restarted = false;
            }
            start += page.items.len() as u64;
            previous = Some((page.fence, page.total));
            cursor = page.next_cursor;
            emit(Update::Preview {
                tracks: page.items.into_iter().map(|i| i.track).collect(),
                total: page.total,
                append,
                more: cursor.is_some(),
            });
            if cursor.is_none() {
                return Ok(());
            }
            self.next.notified().await;
        }
    }

    async fn search(
        &self,
        kind: CatalogKind,
        query: &str,
        emit: &impl Fn(Update),
    ) -> Result<(), ApiError> {
        let mut cursor: Option<String> = None;
        let mut restarted = false;
        let (api, session) = (&self.account.api, &self.account.session);
        loop {
            let page = match cursor.as_deref() {
                None => {
                    read(async || api.unified_search(session, query, Some(kind), 40).await).await?
                }
                Some(token) => {
                    match read(async || api.unified_search_next(session, token).await).await {
                        Err(e) if e.status == 410 && !restarted => {
                            cursor = None;
                            restarted = true;
                            continue;
                        }
                        other => other?,
                    }
                }
            };
            let append = cursor.is_some();
            if append {
                restarted = false;
            }
            cursor = page.next_cursor;
            let choices = page
                .items
                .into_iter()
                .filter(|i| i.kind == kind)
                .map(catalog_choice)
                .collect();
            emit(Update::Search {
                choices,
                append,
                more: cursor.is_some(),
            });
            if cursor.is_none() {
                return Ok(());
            }
            self.next.notified().await;
        }
    }
}

fn references<'a>(node: &'a RulePredicate, out: &mut HashSet<(CatalogKind, &'a str)>) {
    match node {
        RulePredicate::All { args } | RulePredicate::Any { args } => {
            for child in args {
                references(child, out);
            }
        }
        RulePredicate::Not { arg } => references(arg, out),
        RulePredicate::Album { album_id } => {
            out.insert((CatalogKind::Album, album_id));
        }
        RulePredicate::Artist { artist_id } => {
            out.insert((CatalogKind::Artist, artist_id));
        }
        _ => (),
    }
}

fn label(name: &str, empty: &str) -> String {
    let name = pages::ui_text(name);
    if name.is_empty() { empty.into() } else { name }
}

fn playlist_detail(kind: &str, count: Option<u64>) -> String {
    match count {
        None => kind.to_owned(),
        Some(n) => format!("{kind} · {}", pages::count_label(n, "track", "tracks")),
    }
}

fn catalog_choice(item: CatalogItem) -> Choice {
    let (name, detail) = if item.kind == CatalogKind::Artist {
        (
            label(&item.name, "Unknown artist"),
            pages::ui_text(&item.genres.join(", ")),
        )
    } else {
        let credits =
            pages::MusicMetadata::track_credits(&item.artists, item.album_artist.as_ref());
        let artists =
            crate::credits::artist_subtitle(&crate::credits::catalog_credits(&credits, ""));
        (
            label(&item.name, "Untitled album"),
            pages::ui_text(&artists),
        )
    };
    Choice {
        kind: item.kind.singular(),
        id: item.id,
        name,
        detail,
    }
}

fn failure(kind: &'static str, error: ApiError) -> Update {
    let message = match (kind, error.status) {
        ("names", _) => "Tracked playlists unavailable.",
        ("preview", 404) => "A source is no longer available.",
        ("preview", 409) => "Check the playlist and its sources for changes.",
        ("preview", 400 | 422) => "Check the rules and source playlists.",
        ("preview", _) => "Preview unavailable.",
        _ => "Search unavailable.",
    };
    Update::Error { kind, message }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, Origin},
        desk::Access,
    };

    #[test]
    fn queued_updates_cannot_cross_new_queries_login_or_an_offline_roundtrip() {
        let api = Arc::new(Api::new(Origin::parse("https://rules.invalid").unwrap()).unwrap());
        let session = api.test_session();
        let (_access, access) = watch::channel(Some(Access {
            epoch: 5,
            api,
            session: session.clone(),
            offline: false,
            personal: Default::default(),
        }));
        let epoch = AtomicU64::new(5);
        let job = Arc::new(Job {
            account: Account::current(&access).unwrap(),
            revision: 1,
            query: Query::Search(CatalogKind::Artist, "artist".into()),
            ready: AtomicBool::new(false),
            next: Notify::new(),
        });
        let (tx, pending) = watch::channel(Some(job.clone()));
        let queued = pending.clone();
        assert!(job.current(&epoch, &access, &queued));
        epoch.store(6, Ordering::SeqCst);
        assert!(!job.current(&epoch, &access, &queued));
        epoch.store(5, Ordering::SeqCst);
        tx.send_replace(None);
        assert!(!job.current(&epoch, &access, &queued));
        tx.send_replace(Some(job.clone()));
        let reopened = tx.subscribe();
        assert!(job.current(&epoch, &access, &reopened));
        assert!(!job.current(&epoch, &access, &queued));
        session.set_offline(true);
        session.set_offline(false);
        assert!(!job.current(&epoch, &access, &reopened));
    }

    #[test]
    fn nested_and_negated_references_resolve_once_per_catalog_kind() {
        let mut ids = HashSet::new();
        let condition: RulePredicate = serde_json::from_value(serde_json::json!({
            "op":"any","args":[{"op":"artist","artistId":"item"},
            {"op":"not","arg":{"op":"all","args":[{"op":"artist","artistId":"item"},
            {"op":"album","albumId":"item"}]}}]
        }))
        .unwrap();
        references(&condition, &mut ids);
        assert_eq!(
            ids,
            HashSet::from([(CatalogKind::Artist, "item"), (CatalogKind::Album, "item")])
        );
    }
}
