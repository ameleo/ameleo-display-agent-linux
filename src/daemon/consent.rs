// SPDX-License-Identifier: GPL-3.0-only

//! The signed-in user's consent before someone else views or controls the
//! session (`fr.ameleo.Agent.Consent1`).
//!
//! The daemon decides; the session agent of the user in front of the screen
//! only shows. The host asks, the daemon hands the request to that agent,
//! which shows it as a notification and tells the daemon what the user
//! answered (`Daemon1.ConsentAnswer`). While a consent lasts, the agent
//! shows who views or controls the session, with a way to stop it
//! (`Daemon1.ConsentStop`), and a colored border around the screens.
//!
//! Nothing is asked while the session is locked, the greeter shows, or no
//! agent runs for the user; a request that comes while another is shown is
//! refused, so is one left without an answer for [`TIMEOUT_SECS`]. Every
//! consent stops, and the host hears it, when the session locks, the user
//! in front of the screen changes, or the client goes away (`Agent1.Reset`);
//! a new D-Bus session drops them without a word, as the host did.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proto::consent::{CONTROL, TIMEOUT_SECS, VIEW, WHO_MAX};
use tokio::sync::mpsc;
use zbus::Connection;
use zbus::proxy::CacheProperties;

use super::Shared;
use super::agents::Agent;

/// What the agent shows: `(id, kind, who)` of each consent granted.
pub type Granted = (u32, u32, String);

/// Longest wait for the host or the agent to take one message.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// What goes out, in order: to the host D-Bus session the answer is for,
/// or to the agent that shows the consents.
enum Out {
    Answered {
        host: Connection,
        id: u32,
        granted: bool,
    },
    Stopped {
        host: Connection,
        id: u32,
    },
    Ask {
        agent: Arc<Agent>,
        id: u32,
        kind: u32,
        who: String,
    },
    Withdraw {
        agent: Arc<Agent>,
        id: u32,
    },
    Show {
        agent: Arc<Agent>,
        granted: Vec<Granted>,
    },
}

struct Prompt {
    id: u32,
    kind: u32,
    who: String,
    /// Refuses the request when it runs out.
    timer: tokio::task::AbortHandle,
}

#[derive(Default)]
struct Inner {
    /// The request shown to the user.
    prompt: Option<Prompt>,
    /// The consents granted: kind and who, by id.
    granted: BTreeMap<u32, (u32, String)>,
    /// The agent that shows the request and the consents: the active one
    /// when the request came.
    agent: Option<Arc<Agent>>,
}

pub struct Consents {
    inner: Mutex<Inner>,
    out: mpsc::UnboundedSender<Out>,
}

impl Consents {
    /// Starts the task that sends what comes out. Must run within the tokio
    /// runtime.
    pub fn new() -> Self {
        let (out, rx) = mpsc::unbounded_channel();
        tokio::spawn(send_all(rx));
        Self {
            inner: Mutex::default(),
            out,
        }
    }

    fn send(&self, out: Out) {
        let _ = self.out.send(out);
    }

    fn answer_host(&self, shared: &Shared, id: u32, granted: bool) {
        match shared.host() {
            Some(host) => self.send(Out::Answered { host, id, granted }),
            None => tracing::debug!(id, "consent answer dropped: no host session"),
        }
    }

    fn show(&self, inner: &Inner) {
        if let Some(agent) = &inner.agent {
            self.send(Out::Show {
                agent: agent.clone(),
                granted: granted_list(inner),
            });
        }
    }
}

fn granted_list(inner: &Inner) -> Vec<Granted> {
    inner
        .granted
        .iter()
        .map(|(id, (kind, who))| (*id, *kind, who.clone()))
        .collect()
}

/// `who` as the user is shown it: no control characters, at most
/// [`WHO_MAX`] characters.
pub fn clean_who(who: &str) -> String {
    who.chars()
        .filter(|c| !c.is_control())
        .take(WHO_MAX)
        .collect()
}

/// `Consent1.Ask` from the host.
pub fn ask(shared: &Arc<Shared>, id: u32, kind: u32, who: String) -> proto::Result<()> {
    if kind != VIEW && kind != CONTROL {
        return Err(proto::Error::InvalidArgument(format!(
            "unknown consent kind {kind}"
        )));
    }
    let who = clean_who(&who);
    let c = &shared.consents;
    let current = shared.current();
    let locked = shared.locked.load(Ordering::Relaxed);
    let mut inner = c.inner.lock().unwrap();
    let agent = match current {
        Some(agent)
            if !locked
                && inner.prompt.is_none()
                && !inner.granted.contains_key(&id)
                && inner.agent.as_ref().is_none_or(|a| a.id == agent.id) =>
        {
            agent
        }
        _ => {
            tracing::info!(id, kind, locked, "consent refused at once");
            c.answer_host(shared, id, false);
            return Ok(());
        }
    };
    tracing::info!(id, kind, agent = agent.id, "consent asked of the user");
    let timer = {
        let shared = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(TIMEOUT_SECS.into())).await;
            expire(&shared, id);
        })
        .abort_handle()
    };
    inner.prompt = Some(Prompt {
        id,
        kind,
        who: who.clone(),
        timer,
    });
    inner.agent = Some(agent.clone());
    c.send(Out::Ask {
        agent,
        id,
        kind,
        who,
    });
    Ok(())
}

/// No answer in time: the request is refused.
fn expire(shared: &Shared, id: u32) {
    let c = &shared.consents;
    let mut inner = c.inner.lock().unwrap();
    if inner.prompt.as_ref().is_none_or(|p| p.id != id) {
        return;
    }
    inner.prompt = None;
    tracing::info!(id, "consent request expired");
    c.answer_host(shared, id, false);
    if let Some(agent) = inner.agent.clone() {
        c.send(Out::Withdraw { agent, id });
    }
    forget_agent_if_idle(&mut inner);
}

/// `Consent1.End` from the host: the request is withdrawn, or what it
/// granted is over.
pub fn end(shared: &Shared, id: u32) {
    let c = &shared.consents;
    let mut inner = c.inner.lock().unwrap();
    if let Some(p) = inner.prompt.take_if(|p| p.id == id) {
        p.timer.abort();
        tracing::info!(id, "consent request withdrawn by the host");
        if let Some(agent) = inner.agent.clone() {
            c.send(Out::Withdraw { agent, id });
        }
    }
    if inner.granted.remove(&id).is_some() {
        tracing::info!(id, "consent ended by the host");
        c.show(&inner);
    }
    forget_agent_if_idle(&mut inner);
}

/// The user answered, through the agent `agent_id`.
pub fn answered(shared: &Shared, agent_id: u64, id: u32, granted: bool) {
    let c = &shared.consents;
    let mut inner = c.inner.lock().unwrap();
    if inner.agent.as_ref().is_none_or(|a| a.id != agent_id) {
        return;
    }
    let Some(p) = inner.prompt.take_if(|p| p.id == id) else {
        return; // withdrawn, or expired, meanwhile
    };
    p.timer.abort();
    // Locked since the request was shown: the answer no longer holds.
    let granted = granted && !shared.locked.load(Ordering::Relaxed);
    tracing::info!(id, kind = p.kind, granted, "consent answered");
    c.answer_host(shared, id, granted);
    if granted {
        inner.granted.insert(id, (p.kind, p.who));
        c.show(&inner);
    }
    forget_agent_if_idle(&mut inner);
}

/// The user stopped every consent, or control alone, through the agent
/// `agent_id`.
pub fn stop(shared: &Shared, agent_id: u64, control_only: bool) {
    let c = &shared.consents;
    let mut inner = c.inner.lock().unwrap();
    if inner.agent.as_ref().is_none_or(|a| a.id != agent_id) {
        return;
    }
    let ids: Vec<u32> = inner
        .granted
        .iter()
        .filter(|(_, (kind, _))| !control_only || *kind == CONTROL)
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        inner.granted.remove(&id);
        tracing::info!(id, "consent stopped by the user");
        if let Some(host) = shared.host() {
            c.send(Out::Stopped { host, id });
        }
    }
    c.show(&inner);
    forget_agent_if_idle(&mut inner);
}

/// Every consent stops, and the request shown is refused: the host hears
/// it when `tell` (it does not on a new D-Bus session, where it forgot them
/// already).
pub fn stop_all(shared: &Shared, tell: bool) {
    let c = &shared.consents;
    let mut inner = c.inner.lock().unwrap();
    let host = if tell { shared.host() } else { None };
    if let Some(p) = inner.prompt.take() {
        p.timer.abort();
        tracing::info!(id = p.id, "consent request refused: the session changed");
        if let Some(host) = &host {
            c.send(Out::Answered {
                host: host.clone(),
                id: p.id,
                granted: false,
            });
        }
        if let Some(agent) = inner.agent.clone() {
            c.send(Out::Withdraw { agent, id: p.id });
        }
    }
    if !inner.granted.is_empty() {
        for id in std::mem::take(&mut inner.granted).into_keys() {
            tracing::info!(id, "consent stopped");
            if let Some(host) = &host {
                c.send(Out::Stopped {
                    host: host.clone(),
                    id,
                });
            }
        }
        c.show(&inner);
    }
    inner.agent = None;
}

fn forget_agent_if_idle(inner: &mut Inner) {
    if inner.prompt.is_none() && inner.granted.is_empty() {
        inner.agent = None;
    }
}

/// Sends what comes out, one message at a time.
async fn send_all(mut rx: mpsc::UnboundedReceiver<Out>) {
    while let Some(out) = rx.recv().await {
        let what = match &out {
            Out::Answered { .. } | Out::Stopped { .. } => "host",
            _ => "session agent",
        };
        match tokio::time::timeout(SEND_TIMEOUT, send_one(out)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("consent not told to the {what}: {e}"),
            Err(_) => tracing::warn!("consent not told to the {what}: no answer"),
        }
    }
}

async fn send_one(out: Out) -> zbus::Result<()> {
    match out {
        Out::Answered { host, id, granted } => {
            host_consent(&host).await?.answered(id, granted).await
        }
        Out::Stopped { host, id } => host_consent(&host).await?.stopped(id).await,
        Out::Ask {
            agent,
            id,
            kind,
            who,
        } => {
            agent
                .consent()
                .await?
                .ask(id, kind, &who, TIMEOUT_SECS)
                .await
        }
        Out::Withdraw { agent, id } => agent.consent().await?.withdraw(id).await,
        Out::Show { agent, granted } => agent.consent().await?.show(granted).await,
    }
}

async fn host_consent(host: &Connection) -> zbus::Result<proto::HostConsentProxy<'static>> {
    proto::HostConsentProxy::builder(host)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_cleaned() {
        assert_eq!(clean_who("Alice\n\u{1b}[31mB"), "Alice[31mB");
        assert_eq!(clean_who(&"é".repeat(300)).chars().count(), WHO_MAX);
    }
}
