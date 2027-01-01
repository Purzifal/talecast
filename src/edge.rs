//! Lets the Xeneon Edge widget and the Stream Deck plugin show what is playing, and control it.
//! The sound always comes from Talecast's own page. This only passes messages between the two.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{App, Call};

/// How long to keep what was pressed while the page is still loading.
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Default)]
pub struct Edge {
    links: Mutex<Links>,
    count: AtomicU64,
}

#[derive(Default)]
struct Links {
    /// Talecast may be open in more than one place, and the newest is used.
    pages: Vec<(u64, UnboundedSender<String>)>,
    screens: BTreeMap<u64, UnboundedSender<String>>,
    /// The latest message of each kind from the page, for a screen that joins later.
    last: BTreeMap<String, String>,
    /// What was pressed while there was no page to do it.
    pressed: Vec<(Instant, String)>,
}

impl Links {
    fn tell_screens(&self, text: &str) {
        for screen in self.screens.values() {
            let _ = screen.send(text.into());
        }
    }

    fn tell_page(&self, message: Value) {
        if let Some((_, page)) = self.pages.last() {
            let _ = page.send(message.to_string());
        }
    }
}

/// Connects the widget or the plugin.
pub async fn screen(State(app): State<Arc<App>>, headers: HeaderMap, link: WebSocketUpgrade) -> Response {
    if !is_allowed(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    link.on_upgrade(async move |socket| {
        let id = app.edge.count.fetch_add(1, Relaxed);
        let (sender, messages) = unbounded_channel();
        {
            let mut links = app.edge.links.lock().unwrap();
            for text in links.last.values() {
                let _ = sender.send(text.clone());
            }
            if links.pages.is_empty() {
                let _ = sender.send(json!({ "kind": "gone" }).to_string());
            }
            links.screens.insert(id, sender.clone());
            links.tell_page(json!({ "do": "watch", "on": true }));
        }
        carry(socket, messages, |text| pressed(&app, &sender, text)).await;
        let mut links = app.edge.links.lock().unwrap();
        links.screens.remove(&id);
        if links.screens.is_empty() {
            links.tell_page(json!({ "do": "watch", "on": false }));
        }
    })
}

/// Does what was pressed there, which is mostly up to the page.
fn pressed(app: &Arc<App>, sender: &UnboundedSender<String>, text: String) {
    if serde_json::from_str::<Value>(&text).is_ok_and(|v| v["do"] == "library") {
        let (app, sender) = (app.clone(), sender.clone());
        tokio::spawn(async move {
            if let Ok(library) = crate::library(State(app), None).await {
                let mut library = library.0;
                let ready = library["setup"]["audiobooks"].take();
                let (books, places) = (library["books"].take(), library["places"].take());
                let matching = library["matching"].take();
                let reply = json!({ "kind": "library", "books": books, "places": places, "ready": ready, "matching": matching });
                let _ = sender.send(reply.to_string());
            }
        });
        return;
    }
    let mut links = app.edge.links.lock().unwrap();
    if let Some((_, page)) = links.pages.last() {
        let _ = page.send(text);
    } else if let Some(tell) = app.window.get() {
        links.pressed.push((Instant::now(), text));
        tell(Call::Wake);
    } else {
        let _ = sender.send(json!({ "kind": "trouble", "text": "Open Talecast on your PC first." }).to_string());
    }
}

/// Connects Talecast's own page.
pub async fn page(State(app): State<Arc<App>>, headers: HeaderMap, link: WebSocketUpgrade) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()).unwrap_or("");
    if ![format!("http://127.0.0.1:{}", app.port), format!("http://localhost:{}", app.port)].contains(&origin.into()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    link.on_upgrade(async move |socket| {
        let id = app.edge.count.fetch_add(1, Relaxed);
        let (sender, messages) = unbounded_channel();
        {
            let mut links = app.edge.links.lock().unwrap();
            links.pages.push((id, sender.clone()));
            links.tell_page(json!({ "do": "watch", "on": !links.screens.is_empty() }));
            let pressed = std::mem::take(&mut links.pressed);
            for (_, text) in pressed.into_iter().filter(|(when, _)| when.elapsed() < PATIENCE) {
                let _ = sender.send(text);
            }
        }
        carry(socket, messages, |text| {
            let mut links = app.edge.links.lock().unwrap();
            if links.pages.last().is_none_or(|(newest, _)| *newest != id) {
                return;
            }
            links.tell_screens(&text);
            let kind = serde_json::from_str::<Value>(&text).ok().and_then(|v| Some(v["kind"].as_str()?.to_owned()));
            if let Some(kind) = kind.filter(|k| k != "trouble") {
                links.last.insert(kind, text);
            }
        })
        .await;
        let mut links = app.edge.links.lock().unwrap();
        links.pages.retain(|(other, _)| *other != id);
        links.tell_page(json!({ "do": "watch", "on": !links.screens.is_empty() }));
        if links.pages.is_empty() {
            links.tell_screens(&json!({ "kind": "gone" }).to_string());
        }
    })
}

/// Passes messages both ways until either side has gone.
async fn carry(mut socket: WebSocket, mut messages: UnboundedReceiver<String>, mut heard: impl FnMut(String)) {
    loop {
        tokio::select! {
            message = messages.recv() => match message {
                Some(text) => {
                    if socket.send(Message::text(text)).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => heard(text.to_string()),
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Refuses websites. The widget is a file on this computer, run by iCUE.
fn is_allowed(headers: &HeaderMap) -> bool {
    // Browsers always say which page is asking, so this is another program on this computer.
    if !headers.contains_key(header::ORIGIN) {
        return true;
    }
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    match text(header::ORIGIN) {
        "file://" => true,
        // A website can hide its name, but not which browser it is in.
        "null" => text(header::USER_AGENT).contains("QtWebEngine"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websites_cannot_connect() {
        let ask = |origin: &str, agent: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            headers.insert(header::USER_AGENT, agent.parse().unwrap());
            is_allowed(&headers)
        };
        assert!(ask("file://", "Chrome"));
        assert!(ask("null", "QtWebEngine/6.9.3 Chrome"));
        assert!(!ask("null", "Chrome"));
        assert!(!ask("https://example.com", "QtWebEngine/6.9.3"));
        assert!(is_allowed(&HeaderMap::new()));
    }
}
