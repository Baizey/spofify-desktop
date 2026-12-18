//! Settings-only token management. Pin the session on open, including while a
//! draft, confirmation or one-time secret is displayed and no request is running.
use crate::{
    ApiTokens, AppWindow, TokenCopy, TokenForm, TokenLifetime, TokenPage, TokenRow,
    api::{
        ApiError,
        tokens::{Draft, Issued, Token},
    },
    desk::Access,
    pages::{sanitized_label, ui_text},
    presentation::{AccessRx, Worker, session_ended},
};
use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, TimeZone};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::watch;

#[cfg(test)]
#[path = "tokens_tests.rs"]
mod tests;

fn draft<T: TimeZone>(form: TokenForm, now: DateTime<T>) -> Result<Draft, &'static str> {
    let permissions = [(form.read, "read"), (form.write, "write")]
        .into_iter()
        .filter_map(|(checked, name)| checked.then_some(name))
        .collect();
    let seconds = now.timestamp();
    let expiry = match form.lifetime {
        TokenLifetime::Month => now.checked_add_days(Days::new(30)),
        TokenLifetime::Quarter => now.checked_add_days(Days::new(90)),
        TokenLifetime::Year => now.checked_add_months(Months::new(12)),
        TokenLifetime::Custom => {
            let date = form.date.trim();
            NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .ok()
                .filter(|d| d.to_string() == date && date.len() == 10)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|d| now.timezone().from_local_datetime(&d).earliest())
        }
        TokenLifetime::Never => return Draft::new(&form.name, permissions, None, now.timestamp()),
    }
    .ok_or("Enter a valid date as YYYY-MM-DD.")?;
    Draft::new(&form.name, permissions, Some(expiry.timestamp()), seconds)
}

fn local_time(seconds: i64) -> DateTime<Local> {
    DateTime::from_timestamp(seconds, 0)
        .unwrap()
        .with_timezone(&Local)
}

fn row(token: Token) -> TokenRow {
    let permissions = token
        .permissions
        .iter()
        .map(|p| match p.as_str() {
            "read" => "Read".into(),
            "write" => "Write".into(),
            other => ui_text(other),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let now = Local::now();
    let expiry = match token.expires_at.map(local_time) {
        Some(t) if t <= now => format!("Expired {}", t.format("%b %-d, %Y")),
        Some(t) => format!("Expires {}", t.format("%b %-d, %Y")),
        None => "Never expires".into(),
    };
    let last_used = match token.last_used_at.map(local_time) {
        Some(t) if t.year() == now.year() => t.format("%b %-d, %H:%M").to_string(),
        Some(t) => t.format("%b %-d, %Y · %H:%M").to_string(),
        None => "Never".into(),
    };
    let created = local_time(token.created_at).format("%b %-d, %Y · %H:%M");
    let suffix = &token.id[token.id.len().saturating_sub(8)..];
    TokenRow {
        identifier: format!("…{suffix}").into(),
        duplicate: false,
        id: token.id.into(),
        name: sanitized_label(&token.name, 320, 80).into(),
        permissions: permissions.into(),
        expiry: expiry.into(),
        created: created.to_string().into(),
        last_used: last_used.into(),
    }
}

enum Request {
    List,
    Create(Draft),
    Revoke(String),
}

// Access.offline also covers a playback socket gap. Only the cookie grant
// and its network fence determine whether account REST is available.
#[derive(Clone)]
struct Grant {
    access: Access,
    network: watch::Receiver<u64>,
}

impl Grant {
    fn current(rx: &AccessRx) -> Option<Self> {
        let access = rx.borrow().clone()?;
        let network = access.session.network_changes();
        Some(Self { access, network })
    }

    fn matches(&self, current: Option<&Access>) -> bool {
        current.is_some_and(|a| {
            a.epoch == self.access.epoch && a.session.same_grant(&self.access.session)
        })
    }

    async fn ended(&self, rx: &mut AccessRx) {
        let mut network = self.network.clone();
        tokio::select! {
            _ = rx.wait_for(|a| !self.matches(a.as_ref())) => (),
            _ = network.changed() => (),
            _ = session_ended(&self.access.session) => (),
        }
    }
}

struct Job {
    owner: Grant,
    request: Request,
}

enum Update {
    List(Result<Vec<Token>, ApiError>, &'static str),
    Created(Issued),
    Revoked(String),
}

impl Job {
    async fn run(&self) -> Update {
        let (api, session) = (&self.owner.access.api, &self.owner.access.session);
        // If a write's outcome is uncertain, reconcile with a GET. In
        // particular, replaying a creation could orphan a second secret.
        let warning = match &self.request {
            Request::List => "",
            Request::Create(draft) => match api.create_token(session, draft).await {
                Ok(result) => return Update::Created(result),
                Err(e) if e.status == 409 => {
                    "Token limit reached. Revoke an unused or expired token first."
                }
                Err(e) if matches!(e.status, 400..=499) && e.status != 408 => {
                    "The server declined this token."
                }
                Err(_) => "Creation not confirmed. Revoke any new token you couldn’t copy.",
            },
            Request::Revoke(id) => match api.revoke_token(session, id).await {
                Ok(()) => return Update::Revoked(id.clone()),
                Err(e) if e.status == 404 => "This token is no longer available.",
                Err(_) => "Revocation not confirmed. Check the token list.",
            },
        };
        Update::List(api.tokens(session).await, warning)
    }
}

fn apply(panel: &ApiTokens, update: Update) {
    panel.invoke_show(TokenPage::List);
    panel.set_target(Default::default());
    let mut rows: Vec<TokenRow> = match update {
        Update::List(result, warning) => {
            panel.set_error(warning.into());
            panel.set_loaded(result.is_ok());
            match result {
                Ok(tokens) => tokens.into_iter().map(row).collect(),
                Err(_) => {
                    panel.set_error(format!("{warning} Couldn’t load MCP tokens.").trim().into());
                    vec![]
                }
            }
        }
        Update::Created(issued) => {
            panel.invoke_show(TokenPage::Issued);
            panel.set_secret(issued.secret.into());
            std::iter::once(row(issued.token))
                .chain(panel.get_rows().iter())
                .collect()
        }
        Update::Revoked(id) => panel.get_rows().iter().filter(|r| r.id != id).collect(),
    };
    mark_duplicates(&mut rows);
    panel.set_rows(ModelRc::new(VecModel::from(rows)));
}

fn mark_duplicates(rows: &mut [TokenRow]) {
    let mut names = std::collections::HashMap::new();
    let mut identifiers = std::collections::HashMap::new();
    for row in rows.iter() {
        *names.entry(row.name.clone()).or_insert(0) += 1;
        *identifiers.entry(row.identifier.clone()).or_insert(0) += 1;
    }
    for row in rows {
        row.duplicate = names[&row.name] > 1;
        if row.duplicate && identifiers[&row.identifier] > 1 {
            row.identifier = row.id.clone();
        }
    }
}

#[derive(Clone)]
struct Scope {
    access: AccessRx,
    epoch: Arc<AtomicU64>,
}

impl Scope {
    fn current(&self, owner: &Grant) -> bool {
        let access = &owner.access;
        access.epoch == self.epoch.load(Ordering::SeqCst)
            && !access.session.is_offline()
            && !access.session.is_expired()
            && matches!(owner.network.has_changed(), Ok(false))
            && self.access.has_changed().is_ok()
            && owner.matches(self.access.borrow().as_ref())
    }
}

type Pending = watch::Receiver<Option<Arc<Job>>>;

async fn run(ui: slint::Weak<AppWindow>, scope: Scope, mut pending: Pending) {
    let mut access = scope.access.clone();
    while pending.changed().await.is_ok() {
        let Some(job) = pending.borrow_and_update().clone() else {
            continue;
        };
        let post = |result| {
            let (snapshot, scope, job) = (pending.clone(), scope.clone(), job.clone());
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if !matches!(snapshot.has_changed(), Ok(false)) {
                    return;
                }
                let panel = ui.global::<ApiTokens>();
                if let Some(update) = result
                    && ui.get_tokens_allowed()
                    && scope.current(&job.owner)
                {
                    apply(&panel, update);
                } else {
                    panel.invoke_close();
                }
            });
        };
        if !scope.current(&job.owner) {
            post(None);
            continue;
        }
        let mut replacement = pending.clone();
        tokio::select! {
            biased;
            _ = replacement.changed() => (),
            _ = job.owner.ended(&mut access) => post(None),
            _ = async {
                post(Some(job.run().await));
                // Keep watching for logout, expiry or offline after delivery.
                std::future::pending::<()>().await;
            } => unreachable!(),
        }
    }
}

pub(crate) fn install(ui: &AppWindow, access: AccessRx, epoch: Arc<AtomicU64>) -> Worker {
    let (tx, rx) = watch::channel(None::<Arc<Job>>);
    let scope = Scope { access, epoch };
    let panel = ui.global::<ApiTokens>();
    panel.on_account_initial(|name| {
        name.trim()
            .chars()
            .next()
            .unwrap_or('?')
            .to_uppercase()
            .to_string()
            .into()
    });
    let (weak, jobs) = (ui.as_weak(), tx.clone());
    panel.on_close(move || {
        jobs.send_replace(None);
        if let Some(ui) = weak.upgrade() {
            let panel = ui.global::<ApiTokens>();
            panel.invoke_show(TokenPage::Closed);
            panel.set_loaded(false);
            panel.set_rows(Default::default());
            panel.set_target(Default::default());
        }
    });
    let (weak, jobs, login) = (ui.as_weak(), tx.clone(), scope.clone());
    panel.on_open(move || {
        let Some(ui) = weak.upgrade() else { return };
        let panel = ui.global::<ApiTokens>();
        if !ui.get_tokens_allowed() || panel.get_active() {
            return;
        }
        panel.invoke_show(TokenPage::List);
        if let Some(owner) = Grant::current(&login.access).filter(|a| login.current(a)) {
            panel.set_busy(true);
            jobs.send_replace(Some(Arc::new(Job {
                owner,
                request: Request::List,
            })));
        } else {
            panel.set_error("Unavailable offline.".into());
        }
    });
    let jobs = tx.clone();
    let login = scope.clone();
    let owner = move |ui: &AppWindow| {
        let pending = jobs.borrow();
        let job = pending.as_ref()?;
        (ui.get_tokens_allowed() && login.current(&job.owner)).then(|| job.owner.clone())
    };
    let (weak, current) = (ui.as_weak(), owner.clone());
    panel.on_copy(move |target| {
        let Some(ui) = weak.upgrade() else { return };
        let panel = ui.global::<ApiTokens>();
        if panel.get_busy() {
            return;
        }
        let Some(owner) = current(&ui) else {
            panel.invoke_close();
            return;
        };
        let access = &owner.access;
        let Ok((origin, _)) = access.api.authenticated_account(&access.session) else {
            panel.invoke_close();
            return;
        };
        let Some(text) = copy_text(target, panel.get_page(), origin, &panel.get_secret()) else {
            return;
        };
        let copied = copy_sensitive(&text);
        panel.set_copied(if copied { target } else { TokenCopy::None });
        panel.set_copy_failed(!copied);
    });
    let weak = ui.as_weak();
    let submit = move |page, form| {
        let Some(ui) = weak.upgrade() else { return };
        let panel = ui.global::<ApiTokens>();
        if panel.get_busy() || panel.get_page() != page {
            return;
        }
        let Some(owner) = owner(&ui) else {
            panel.invoke_close();
            return;
        };
        let request = match page {
            TokenPage::Create => match draft(form, Local::now()) {
                Ok(draft) => Request::Create(draft),
                Err(error) => {
                    panel.set_error(error.into());
                    return;
                }
            },
            TokenPage::Confirm => {
                let target = panel.get_target();
                if !panel.get_rows().iter().any(|r| r == target) {
                    return;
                }
                Request::Revoke(target.id.into())
            }
            _ => return,
        };
        panel.set_busy(true);
        panel.set_error("".into());
        tx.send_replace(Some(Arc::new(Job { owner, request })));
    };
    let create = submit.clone();
    panel.on_create(move |form| create(TokenPage::Create, form));
    panel.on_revoke(move || submit(TokenPage::Confirm, TokenForm::default()));
    let weak = ui.as_weak();
    Worker::start("desktop-api-tokens", move || run(weak, scope, rx))
}

// Only build a credential-bearing configuration on an explicit copy from
// the one-time result. The overview never reuses a token or a clipboard value.
fn copy_text(target: TokenCopy, page: TokenPage, origin: &str, secret: &str) -> Option<String> {
    let endpoint = format!("{origin}/mcp");
    let token = match (page, target) {
        (TokenPage::List | TokenPage::Issued, TokenCopy::Endpoint) => return Some(endpoint),
        (TokenPage::List, TokenCopy::Template) => "<token>",
        (TokenPage::Issued, TokenCopy::Configuration) if !secret.is_empty() => secret,
        (TokenPage::Issued, TokenCopy::Token) if !secret.is_empty() => return Some(secret.into()),
        _ => return None,
    };
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "spofify": {
                "url": endpoint,
                "headers": {"Authorization": format!("Bearer {token}")}
            }
        }
    }))
    .ok()
}

fn copy_sensitive(text: &str) -> bool {
    // X11 needs a live clipboard owner. Never inspect the previous clipboard.
    thread_local! { static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) }; }
    CLIPBOARD.with_borrow_mut(|clipboard| {
        if clipboard.is_none() {
            *clipboard = arboard::Clipboard::new().ok();
        }
        let Some(clipboard) = clipboard else {
            return false;
        };
        let set = clipboard.set();
        #[cfg(target_os = "linux")]
        let set = arboard::SetExtLinux::exclude_from_history(set);
        set.text(text).is_ok()
    })
}
