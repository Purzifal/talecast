//! Lets phones, tablets and other computers on the same network use Talecast.
//! It is off until the user turns it on, and every device needs the code.

use std::{
    net::{IpAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
};
use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::AbortHandle};

use crate::{App, Error, load, save};

/// Marks a request as coming from another device.
#[derive(Clone)]
pub struct Away;

/// Kept in devices.json.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Kept {
    on: bool,
    code: String,
}

#[derive(Default)]
pub struct Devices {
    kept: Mutex<Kept>,
    serving: Mutex<Option<AbortHandle>>,
}

#[derive(Deserialize)]
pub struct Wish {
    on: bool,
    /// Whether to change the code, which disconnects every device.
    #[serde(default)]
    renew: bool,
}

impl App {
    /// Other devices use the next port along, so that this computer's own stays private.
    fn devices_port(&self) -> u16 {
        self.port.wrapping_add(1)
    }

    pub async fn load_devices(self: &Arc<Self>) {
        let kept: Kept = load(&self.root.join("devices.json"));
        let on = kept.on;
        *self.devices.kept.lock().unwrap() = kept;
        if on && self.serve_devices().await.is_err() {
            self.devices.kept.lock().unwrap().on = false;
        }
    }

    pub async fn set_devices(self: &Arc<Self>, wish: Wish) -> Result<Value, Error> {
        if wish.on {
            self.serve_devices().await?;
        } else if let Some(serving) = self.devices.serving.lock().unwrap().take() {
            serving.abort();
        }
        {
            let mut kept = self.devices.kept.lock().unwrap();
            kept.on = wish.on;
            if wish.renew || kept.code.is_empty() {
                kept.code = new_code()?;
            }
            save(&self.root.join("devices.json"), &*kept)?;
        }
        Ok(self.devices_state())
    }

    /// What the user needs to connect a device.
    pub fn devices_state(&self) -> Value {
        let kept = self.devices.kept.lock().unwrap().clone();
        let address = own_address().map(|ip| format!("http://{ip}:{}", self.devices_port()));
        let picture = address.as_ref().filter(|_| kept.on).and_then(|a| picture(&format!("{a}/?key={}", kept.code)));
        json!({ "on": kept.on, "code": kept.code, "address": address, "picture": picture })
    }

    async fn serve_devices(self: &Arc<Self>) -> Result<(), Error> {
        if self.devices.serving.lock().unwrap().is_some() {
            return Ok(());
        }
        let port = self.devices_port();
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .map_err(|e| format!("Other devices cannot connect, because port {port} is not available ({e})."))?;
        let router: Router = crate::shared_routes()
            .layer(middleware::from_fn_with_state(self.clone(), with_code))
            .with_state(self.clone());
        let task = tokio::spawn(async move { drop(axum::serve(listener, router).await) });
        *self.devices.serving.lock().unwrap() = Some(task.abort_handle());
        Ok(())
    }
}

/// Lets in only devices that have the code. They keep it as a cookie.
async fn with_code(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let Kept { on, code } = app.devices.kept.lock().unwrap().clone();
    if !on || code.is_empty() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.uri().path() == "/icon.png" {
        return next.run(request).await;
    }
    if cookie(request.headers()) == Some(&code) {
        request.extensions_mut().insert(Away);
        return next.run(request).await;
    }
    let front = request.uri().path() == "/";
    let typed = request.uri().query().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("key=")));
    if front && typed.is_some_and(|t| tidy(t) == code) {
        let cookie = format!("talecast={code}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax");
        return ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response();
    }
    // Makes guessing hopeless.
    tokio::time::sleep(Duration::from_secs(1)).await;
    if front {
        let note = if typed.is_some() { "That code is not right. Please try again." } else { "" };
        (StatusCode::UNAUTHORIZED, Html(include_str!("code.html").replace("NOTE", note))).into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    let all = headers.get_all(header::COOKIE).iter().filter_map(|c| c.to_str().ok());
    all.flat_map(|c| c.split(';')).find_map(|c| c.trim().strip_prefix("talecast="))
}

fn tidy(typed: &str) -> String {
    typed.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_uppercase()
}

/// Eight letters and numbers, without any that look alike.
fn new_code() -> Result<String, Error> {
    const LETTERS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| LETTERS[*b as usize % LETTERS.len()] as char).collect())
}

/// This computer's address on the home network. Choosing a target only asks Windows which
/// connection it would use. Nothing is sent.
fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    socket.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
}

/// A QR code, as the outline and width of an SVG picture.
fn picture(text: &str) -> Option<Value> {
    let code = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let mut path = String::new();
    for y in 0..code.size() {
        for x in (0..code.size()).filter(|x| code.get_module(*x, y)) {
            path += &format!("M{x} {y}h1v1h-1z");
        }
    }
    Some(json!({ "path": path, "size": code.size() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_cookies() {
        let code = new_code().unwrap();
        assert_eq!(tidy(&format!("{}-{}", code[..4].to_lowercase(), &code[4..])), code);
        let mut headers = HeaderMap::new();
        assert_eq!(cookie(&headers), None);
        headers.insert(header::COOKIE, "other=1; talecast=ABCD2345".parse().unwrap());
        assert_eq!(cookie(&headers), Some("ABCD2345"));
    }
}
