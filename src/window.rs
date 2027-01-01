//! Shows Talecast in a window of its own, using the web view that is part of Windows.

use std::{
    path::Path,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tao::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    platform::windows::IconExtWindows,
    window::{Icon, Theme, Window, WindowBuilder},
};
use tray_icon::{
    MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem},
};
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2EnvironmentCompletedHandler,
    Microsoft::Web::WebView2::Win32::{
        CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    },
};
use windows_core::{HSTRING, PCWSTR};
use wry::{NewWindowResponse, WebView, WebViewBuilder, WebViewBuilderExtWindows};

use crate::{App, Call, load, open, save};

enum News {
    Call(Call),
    /// The page has saved the place in the book, and nothing is playing.
    Saved,
    /// The page has saved the place, but a book is still playing.
    Playing,
    Quit,
}

/// The window and its page. Dropping it gives back all the memory they use.
struct Ui {
    // The order matters: the page must go before the window it is in.
    view: Option<WebView>,
    window: Window,
}

/// How the window was left.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Shape {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    full: bool,
}

/// Shows the app until it is closed, which ends the program unless it is kept in the tray.
pub fn show(app: Arc<App>, url: String) -> ! {
    let events: EventLoop<News> = EventLoopBuilder::with_user_event().build();
    let file = app.root.join("Cache/window.json");
    let news = events.create_proxy();
    let sender = news.clone();
    let _ = app.window.set(Box::new(move |call| {
        let _ = sender.send_event(if matches!(call, Call::Quit) { News::Quit } else { News::Call(call) });
    }));
    let sender = news.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
            let _ = sender.send_event(News::Call(Call::Show));
        }
    }));
    let sender = news.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let _ = sender.send_event(if event.id == "quit" { News::Quit } else { News::Call(Call::Show) });
    })));

    let mut last: Shape = load(&file);
    let mut ui = Some(Ui::new(&events, &app, &url, &news, last.clone(), true));
    let mut tray = tray(&app);
    let mut hidden = false; // closed by the user, but not unloaded yet
    let mut quitting = false;
    events.run(move |event, target, flow| {
        let mut finished = false;
        match event {
            // Sleep until something happens. Without this it would keep looking, and never rest.
            Event::NewEvents(StartCause::Init) => *flow = ControlFlow::Wait,
            Event::WindowEvent { event: WindowEvent::Moved(_) | WindowEvent::Resized(_), .. } if !hidden => {
                if let Some(ui) = &ui {
                    last = shape(&ui.window, last.clone());
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } | Event::UserEvent(News::Quit) => {
                quitting |= matches!(event, Event::UserEvent(News::Quit)) || tray.is_none();
                match &ui {
                    Some(ui) => {
                        if !hidden {
                            last = shape(&ui.window, last.clone());
                            let _ = save(&file, &last);
                        }
                        hidden = true;
                        ui.window.set_visible(false);
                        // Give the page a moment to save the place in the book.
                        ui.tell(if quitting { "leave(false)" } else { "leave(true)" });
                        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(1500));
                    }
                    None => finished = true,
                }
            }
            // It carries on playing without its window, and unloads once it is paused.
            Event::UserEvent(News::Playing) if !quitting => *flow = ControlFlow::Wait,
            Event::UserEvent(News::Saved | News::Playing) => finished = hidden,
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => finished = hidden,
            Event::UserEvent(News::Call(Call::Show)) if !quitting => {
                *flow = ControlFlow::Wait;
                let ui = ui.get_or_insert_with(|| Ui::new(target, &app, &url, &news, last.clone(), true));
                if std::mem::take(&mut hidden) {
                    ui.tell("back()");
                    ui.window.set_visible(true);
                }
                ui.window.set_minimized(false);
                ui.window.set_focus();
            }
            // The page unloads by itself again later, just as if the window had been closed.
            Event::UserEvent(News::Call(Call::Wake)) if !quitting && ui.is_none() => {
                ui = Some(Ui::new(target, &app, &url, &news, last.clone(), false));
                hidden = true;
            }
            Event::UserEvent(News::Call(Call::Tray)) => tray = self::tray(&app),
            _ => {}
        }
        if finished && quitting {
            tray = None; // otherwise its icon can linger
            app.finish_update();
            *flow = ControlFlow::Exit;
        } else if finished {
            ui = None;
            hidden = false;
            *flow = ControlFlow::Wait;
        }
    })
}

impl Ui {
    fn new(
        target: &EventLoopWindowTarget<News>,
        app: &App,
        url: &str,
        news: &EventLoopProxy<News>,
        old: Shape,
        seen: bool,
    ) -> Self {
        let window = build(target, old, seen);
        let home = format!("{url}/");
        let news = news.clone();
        let mut builder = WebViewBuilder::new();
        if let Some(browser) = browser(&app.root.join("Cache/window")) {
            builder = builder.with_environment(browser);
        }
        let view = builder
            .with_background_color((11, 7, 8, 255))
            .with_url(if seen { home.clone() } else { format!("{home}#away") })
            .with_ipc_handler(move |message| {
                let playing = message.body() == "playing";
                let _ = news.send_event(if playing { News::Playing } else { News::Saved });
            })
            // Links to other places open in the usual browser.
            .with_navigation_handler(move |to| to.starts_with(&home) || outside(&to))
            .with_new_window_req_handler(|to, _| {
                outside(&to);
                NewWindowResponse::Deny
            })
            .build(&window)
            .ok();
        if view.is_none() {
            window.set_title("Talecast is open in your browser. Close this window to stop it.");
            open(url.as_ref());
        }
        Self { view, window }
    }

    fn tell(&self, script: &str) {
        if let Some(view) = &self.view {
            let _ = view.evaluate_script(script);
        }
    }
}

/// Starts the web view that is part of Windows, and tells it to keep crash reports to itself.
/// It would otherwise send them to Microsoft.
fn browser(folder: &Path) -> Option<ICoreWebView2Environment> {
    let options = CoreWebView2EnvironmentOptions::default();
    // No checks of addresses online, and sound may start when a key is pressed on a Stream Deck.
    let switches = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required";
    unsafe {
        options.set_additional_browser_arguments(switches.into());
        options.set_is_custom_crash_reporting_enabled(true);
    }
    let options = ICoreWebView2EnvironmentOptions::from(options);
    let folder = HSTRING::from(folder);
    let (sender, made) = std::sync::mpsc::channel();
    let start = move |done| unsafe {
        CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, &options, &done).map_err(Into::into)
    };
    let finish = move |result: windows_core::Result<()>, browser| {
        let _ = sender.send(result.ok().and(browser));
        Ok(())
    };
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(Box::new(start), Box::new(finish)).ok()?;
    made.recv().ok()?
}

/// The icon beside the clock, if the user wants it.
fn tray(app: &App) -> Option<TrayIcon> {
    if !app.close_to_tray.load(Relaxed) {
        return None;
    }
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("open", "Open Talecast", true, None)).ok()?;
    menu.append(&MenuItem::with_id("quit", "Quit", true, None)).ok()?;
    TrayIconBuilder::new()
        .with_tooltip("Talecast")
        .with_icon(tray_icon::Icon::from_resource(1, None).ok()?)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .ok()
}

/// Explains why Talecast could not start.
pub fn problem(text: &str) -> ! {
    let events = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Talecast")
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_theme(Some(Theme::Dark))
        .with_inner_size(tao::dpi::LogicalSize::new(560, 220))
        .build(&events)
        .expect("a window");
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    let mut context = wry::WebContext::new(Some(std::env::temp_dir().join("Talecast")));
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_background_color((18, 11, 11, 255))
        .with_html(format!(
            "<body style='background:#120b0b;color:#fff;font:17px/1.5 Segoe UI;margin:36px'>\
             <h1 style='font-size:22px'>Talecast could not start</h1><p>{text}"
        ))
        .build(&window);
    if view.is_err() {
        window.set_title(&text);
    }
    events.run(move |event, _, flow| {
        let _keep = &view;
        *flow = match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => ControlFlow::Exit,
            _ => ControlFlow::Wait,
        }
    })
}

fn build(events: &EventLoopWindowTarget<News>, old: Shape, seen: bool) -> Window {
    let builder = WindowBuilder::new()
        .with_title("Talecast")
        .with_visible(seen)
        .with_window_icon(Icon::from_resource(1, None).ok())
        .with_theme(Some(Theme::Dark))
        .with_background_color((11, 7, 8, 255))
        .with_min_inner_size(tao::dpi::LogicalSize::new(360, 420))
        .with_maximized(old.full);
    // Use the old place only if it is still on a screen.
    let on_screen = events.available_monitors().any(|m| {
        let (at, size) = (m.position(), m.size());
        let (x, y) = (old.x + 100, old.y + 20);
        x >= at.x && y >= at.y && x < at.x + size.width as i32 && y < at.y + size.height as i32
    });
    let builder = if old.width > 0 && on_screen {
        builder
            .with_position(PhysicalPosition::new(old.x, old.y))
            .with_inner_size(PhysicalSize::new(old.width, old.height))
    } else if let Some(screen) = events.primary_monitor() {
        let size = screen.size();
        let height = (size.height * 3 / 4).min(size.width * 9 / 20);
        let width = height * 16 / 9;
        let left = screen.position().x + (size.width - width) as i32 / 2;
        let top = screen.position().y + (size.height - height) as i32 / 3;
        builder.with_position(PhysicalPosition::new(left, top)).with_inner_size(PhysicalSize::new(width, height))
    } else {
        builder
    };
    builder.build(events).expect("a window")
}

/// The window as it is now. Its size is only noted when it is not maximised or minimised.
fn shape(window: &Window, last: Shape) -> Shape {
    if window.is_minimized() {
        return last;
    }
    if window.is_maximized() {
        return Shape { full: true, ..last };
    }
    let at = window.outer_position().unwrap_or_default();
    let size = window.inner_size();
    Shape { x: at.x, y: at.y, width: size.width, height: size.height, full: false }
}

fn outside(url: &str) -> bool {
    if url.starts_with("https://") {
        open(url.as_ref());
    }
    false
}
