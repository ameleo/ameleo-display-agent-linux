// SPDX-License-Identifier: GPL-3.0-only

//! The consent requests and the consents granted, as the user sees them
//! (`fr.ameleo.DisplayAgent.Consent1`, see `crate::daemon::consent`).
//!
//! A request is a critical notification of the desktop
//! (`org.freedesktop.Notifications`) with Refuse and Accept: it stays until
//! answered, and anything but Accept refuses it (closing it, clicking its
//! text). Accept does nothing for a second after it appears, so that a
//! click meant for something else does not answer it: the request then
//! shows again. The daemon refuses it after the timeout.
//!
//! While a consent lasts, a resident notification says who sees or
//! controls the session, with Stop (and Take control back under control);
//! closed, it comes back. A colored border runs around the screens: orange
//! under control, blue when the screen is only seen.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use proto::consent::{CONTROL, VIEW, WHO_MAX};
use tokio::sync::mpsc;

use super::{gnome, wayland};
use crate::ipc::DaemonProxy;

/// Accept does nothing this long after the request appears.
const ARM: Duration = Duration::from_secs(1);
/// `NotificationClosed` reasons.
const CLOSED_BY_USER: u32 = 2;
/// Notification urgency: critical ones stay until the user acts.
const CRITICAL: u8 = 2;

/// The border colors, `0xAARRGGBB`.
pub const CONTROL_COLOR: u32 = 0xFFC4_4F00;
pub const VIEW_COLOR: u32 = 0xFF00_5FB8;

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, zbus::Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

pub enum Cmd {
    Ask { id: u32, kind: u32, who: String },
    Withdraw { id: u32 },
    Show { granted: Vec<(u32, u32, String)> },
}

/// What the daemon calls, on the session agent's connection.
pub struct ConsentIface(pub mpsc::UnboundedSender<Cmd>);

#[zbus::interface(name = "fr.ameleo.DisplayAgent.Consent1")]
impl ConsentIface {
    fn ask(&self, id: u32, kind: u32, who: String, _timeout_secs: u32) {
        let who = who
            .chars()
            .filter(|c| !c.is_control())
            .take(WHO_MAX)
            .collect();
        let _ = self.0.send(Cmd::Ask { id, kind, who });
    }

    fn withdraw(&self, id: u32) {
        let _ = self.0.send(Cmd::Withdraw { id });
    }

    fn show(&self, granted: Vec<(u32, u32, String)>) {
        let _ = self.0.send(Cmd::Show { granted });
    }
}

/// Where the border around the screens is drawn.
pub enum Border {
    /// A layer-shell overlay (KWin, wlroots).
    Wayland(wayland::Handle),
    /// The GNOME Shell extension.
    Gnome(gnome::Handle),
    None,
}

impl Border {
    async fn set(&self, color: Option<u32>) {
        match self {
            Border::Wayland(w) => w.border(color),
            Border::Gnome(g) => g.border(color).await,
            Border::None => {}
        }
    }
}

/// The user's language: French or English.
fn french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.starts_with("fr"))
}

struct Texts {
    french: bool,
}

impl Texts {
    fn t(&self, en: &'static str, fr: &'static str) -> &'static str {
        if self.french { fr } else { en }
    }

    fn title(&self) -> &'static str {
        self.t("Remote access", "Accès à distance")
    }

    /// The request: its heading and its text.
    fn request(&self, kind: u32, who: &str) -> (&'static str, String) {
        let (heading, what) = if kind == CONTROL {
            (
                self.t("Request to control your session", "Demande de prise de main"),
                self.t(
                    "asks to control your session: their keyboard and mouse would act on your computer, besides yours.",
                    "demande à prendre la main sur votre session : son clavier et sa souris agiraient sur votre ordinateur, en plus des vôtres.",
                ),
            )
        } else {
            (
                self.t("Request to see your screen", "Demande de partage d'écran"),
                self.t("asks to see your screen.", "demande à voir votre écran."),
            )
        };
        let footer = self.t(
            "Without an answer within 30 seconds, the request is refused.",
            "Sans réponse dans les 30 secondes, la demande sera refusée.",
        );
        (heading, format!("{who} {what}\n\n{footer}"))
    }

    /// One line per person: what they do.
    fn granted(&self, granted: &BTreeMap<u32, (u32, String)>) -> String {
        let mut people: Vec<(&str, bool)> = Vec::new();
        for (kind, who) in granted.values() {
            match people.iter_mut().find(|(w, _)| *w == who) {
                Some((_, control)) => *control |= *kind == CONTROL,
                None => people.push((who, *kind == CONTROL)),
            }
        }
        people
            .iter()
            .map(|(who, control)| {
                if *control {
                    format!(
                        "{who} {}",
                        self.t("controls your session.", "a la main sur votre session.")
                    )
                } else {
                    format!("{who} {}", self.t("sees your screen.", "voit votre écran."))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `text` for a notification body that may hold markup.
fn escape(text: &str, markup: bool) -> String {
    if !markup {
        return text.to_owned();
    }
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

struct Prompt {
    id: u32,
    kind: u32,
    who: String,
    /// Its notification, and when it appeared.
    note: u32,
    shown: Instant,
}

struct Ui {
    daemon: DaemonProxy<'static>,
    notes: Option<NotificationsProxy<'static>>,
    markup: bool,
    texts: Texts,
    border: Border,
    prompt: Option<Prompt>,
    granted: BTreeMap<u32, (u32, String)>,
    /// The notification of the consents granted.
    indicator: u32,
}

/// Shows the requests and the consents the daemon sends on `rx`.
pub async fn run(
    mut rx: mpsc::UnboundedReceiver<Cmd>,
    daemon: DaemonProxy<'static>,
    border: Border,
) {
    let notes = match zbus::Connection::session().await {
        Ok(conn) => NotificationsProxy::builder(&conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .ok(),
        Err(e) => {
            tracing::warn!("no session bus, consent requests are refused: {e}");
            None
        }
    };
    let (mut actions, mut closed) = match &notes {
        Some(n) => (
            n.receive_action_invoked().await.ok(),
            n.receive_notification_closed().await.ok(),
        ),
        None => (None, None),
    };
    let markup = match &notes {
        Some(n) => n
            .get_capabilities()
            .await
            .is_ok_and(|caps| caps.iter().any(|c| c == "body-markup")),
        None => false,
    };
    let mut ui = Ui {
        daemon,
        notes,
        markup,
        texts: Texts { french: french() },
        border,
        prompt: None,
        granted: BTreeMap::new(),
        indicator: 0,
    };
    loop {
        // A notification closed by one of its actions sends the action
        // first: both signals are queued in the order they came, so the
        // actions are looked at before the closings.
        tokio::select! {
            biased;
            Some(sig) = next(&mut actions) => {
                if let Ok(a) = sig.args() {
                    ui.action(a.id, &a.action_key).await;
                }
            }
            Some(sig) = next(&mut closed) => {
                if let Ok(a) = sig.args() {
                    ui.closed(a.id, a.reason).await;
                }
            }
            cmd = rx.recv() => match cmd {
                Some(cmd) => ui.command(cmd).await,
                None => return,
            },
        }
    }
}

/// The next item of a stream that may not be there (then never).
async fn next<S: futures_util::Stream + Unpin>(s: &mut Option<S>) -> Option<S::Item> {
    match s {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

impl Ui {
    async fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Ask { id, kind, who } => {
                if kind != VIEW && kind != CONTROL {
                    return self.answer(id, false).await;
                }
                if let Some(old) = self.prompt.take() {
                    self.close(old.note).await;
                }
                self.prompt = Some(Prompt {
                    id,
                    kind,
                    who,
                    note: 0,
                    shown: Instant::now(),
                });
                self.show_prompt().await;
            }
            Cmd::Withdraw { id } => {
                if let Some(p) = self.prompt.take_if(|p| p.id == id) {
                    self.close(p.note).await;
                }
            }
            Cmd::Show { granted } => {
                self.granted = granted
                    .into_iter()
                    .map(|(id, kind, who)| (id, (kind, who)))
                    .collect();
                self.refresh().await;
            }
        }
    }

    /// Shows the request, or refuses it when it cannot be shown.
    async fn show_prompt(&mut self) {
        let Some(p) = &self.prompt else { return };
        let (heading, body) = self.texts.request(p.kind, &p.who);
        let body = escape(&body, self.markup);
        let actions = [
            "refuse",
            self.texts.t("Refuse", "Refuser"),
            "accept",
            self.texts.t("Accept", "Accepter"),
        ];
        let icon = if p.kind == CONTROL {
            "dialog-warning"
        } else {
            "dialog-information"
        };
        let res = self.notify(0, icon, heading, &body, &actions, false).await;
        match res {
            Ok(note) => {
                if let Some(p) = &mut self.prompt {
                    p.note = note;
                    p.shown = Instant::now();
                }
            }
            Err(e) => {
                tracing::warn!("cannot show the consent request, refused: {e}");
                if let Some(p) = self.prompt.take() {
                    self.answer(p.id, false).await;
                }
            }
        }
    }

    async fn action(&mut self, note: u32, key: &str) {
        if let Some(p) = self.prompt.as_ref().filter(|p| p.note == note && note != 0) {
            let early = p.shown.elapsed() < ARM;
            match key {
                "accept" if early => {
                    tracing::info!(id = p.id, "consent accepted too soon, asked again");
                    self.show_prompt().await;
                }
                "accept" => {
                    let p = self.prompt.take().expect("checked above");
                    self.answer(p.id, true).await;
                }
                _ => {
                    let p = self.prompt.take().expect("checked above");
                    self.answer(p.id, false).await;
                }
            }
            return;
        }
        if note == self.indicator && note != 0 {
            let control_only = match key {
                "stop" => false,
                "take-back" => true,
                _ => return,
            };
            if let Err(e) = self.daemon.consent_stop(control_only).await {
                tracing::warn!("cannot tell the daemon the consent stopped: {e}");
            }
        }
    }

    async fn closed(&mut self, note: u32, reason: u32) {
        if note == 0 {
            return;
        }
        // Closed without an answer: refused. A notification Accept closes
        // comes here after its action, when the request is gone already.
        if self.prompt.as_ref().is_some_and(|p| p.note == note) {
            let p = self.prompt.take().expect("checked above");
            self.answer(p.id, false).await;
            return;
        }
        if note == self.indicator {
            self.indicator = 0;
            // The user may not hide who sees the session.
            if reason == CLOSED_BY_USER {
                self.refresh().await;
            }
        }
    }

    async fn answer(&self, id: u32, granted: bool) {
        tracing::info!(id, granted, "consent answered by the user");
        if let Err(e) = self.daemon.consent_answer(id, granted).await {
            tracing::warn!("cannot tell the daemon the consent answer: {e}");
        }
    }

    /// The indicator and the border, for the consents granted now.
    async fn refresh(&mut self) {
        if self.granted.is_empty() {
            let note = std::mem::take(&mut self.indicator);
            self.close(note).await;
            self.border.set(None).await;
            return;
        }
        let controlled = self.granted.values().any(|(kind, _)| *kind == CONTROL);
        self.border
            .set(Some(if controlled {
                CONTROL_COLOR
            } else {
                VIEW_COLOR
            }))
            .await;
        let body = escape(&self.texts.granted(&self.granted), self.markup);
        let mut actions = vec!["stop", self.texts.t("Stop", "Arrêter")];
        if controlled {
            actions.extend([
                "take-back",
                self.texts.t("Take control back", "Reprendre la main"),
            ]);
        }
        let icon = if controlled {
            "dialog-warning"
        } else {
            "dialog-information"
        };
        let title = self.texts.title();
        match self
            .notify(self.indicator, icon, title, &body, &actions, true)
            .await
        {
            Ok(note) => self.indicator = note,
            Err(e) => tracing::warn!("cannot show who sees the session: {e}"),
        }
    }

    async fn notify(
        &self,
        replaces: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        resident: bool,
    ) -> zbus::Result<u32> {
        let Some(notes) = &self.notes else {
            return Err(zbus::Error::Failure("no notification server".into()));
        };
        let mut hints = HashMap::new();
        hints.insert("urgency", zbus::Variant::from(CRITICAL));
        hints.insert("resident", zbus::Variant::from(resident));
        notes
            .notify(
                self.texts.title(),
                replaces,
                icon,
                summary,
                body,
                actions,
                hints,
                0,
            )
            .await
    }

    async fn close(&self, note: u32) {
        if note == 0 {
            return;
        }
        if let Some(notes) = &self.notes {
            let _ = notes.close_notification(note).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_per_person() {
        let t = Texts { french: true };
        let granted = BTreeMap::from([
            (1, (VIEW, "Alice".to_string())),
            (2, (CONTROL, "Alice".to_string())),
            (3, (VIEW, "Bob".to_string())),
        ]);
        assert_eq!(
            t.granted(&granted),
            "Alice a la main sur votre session.\nBob voit votre écran."
        );
    }

    #[test]
    fn markup_is_escaped() {
        assert_eq!(escape("<b>A & B</b>", true), "&lt;b&gt;A &amp; B&lt;/b&gt;");
        assert_eq!(escape("<b>", false), "<b>");
    }
}
