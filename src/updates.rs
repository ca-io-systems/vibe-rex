//! In-app updates for every platform, through Velopack.
//!
//! Release builds packaged with `vpk pack` (see packaging/package.py) know their
//! own install. They read the release feed from GitHub Releases when gx opens
//! and every few hours after. A newer version shows a notice in the window's
//! bottom right corner: Update downloads it (full or delta), then Restart
//! installs it. A downloaded update is otherwise applied the next time gx starts.
//! Development builds and other installs (cargo, the .deb, the tarballs) are not
//! Velopack installs, so they never check on their own.

use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use gpui::{div, prelude::*, AnyElement, App, FontWeight, Global, MouseButton, SharedString};
use velopack::{sources::GithubSource, UpdateCheck, UpdateInfo, UpdateManager, VelopackApp};

use crate::{
    shell::Rect,
    theme::{px, rgb, rgba},
    ui::{ACCENT, DANGER, HOVER_BG, INK, MUTED, line_icon},
};

/// The app repository whose GitHub Releases carry the Velopack feed.
// Vibe Rex fork: updates come from the fork, so an upstream Vibe release never
// replaces the Rex terminal host.
const RELEASES_REPO: &str = "https://github.com/ca-io-systems/vibe-rex";
/// How often a long-running gx looks for a newer release.
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// How soon it looks again when it couldn't (offline at launch, say).
const RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Velopack's requests never time out by themselves.
const CHECK_TIMEOUT: Duration = Duration::from_secs(45);

/// The notice's size and its gaps from the window's edges, in unscaled points.
const WIDTH: f32 = 340.;
const HEIGHT: f32 = 56.;
const GAP: f32 = 14.;
/// Clears the model picker, which has the corner itself.
const BOTTOM: f32 = 52.;
/// Clears the top bar.
const TOP: f32 = 44.;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Retry {
    Check,
    Download,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Stage {
    Idle,
    /// Only for a check the user asked for; the others are silent.
    Checking,
    UpToDate(String),
    Available,
    /// Percent done.
    Downloading(i16),
    Ready,
    Failed { title: String, detail: String, retry: Option<Retry> },
}

enum Found {
    Update(Box<UpdateInfo>),
    UpToDate(String),
    Failed(String),
    /// Not a Velopack install.
    Unsupported,
}

/// Where updating has got to, shared by every window.
pub struct Updates {
    stage: Stage,
    info: Option<Box<UpdateInfo>>,
    hidden: bool,
    /// The version whose notice was closed; it stays closed until gx reopens.
    dismissed: Option<String>,
    /// A check is running, and whether the user is waiting on it.
    checking: bool,
    manual: bool,
    /// A GX_SHOW preview: nothing checks, downloads or installs.
    preview: bool,
}

impl Global for Updates {}

impl Updates {
    fn new() -> Self {
        Updates { stage: Stage::Idle, info: None, hidden: false, dismissed: None, checking: false, manual: false, preview: false }
    }

    fn version(&self) -> &str {
        self.info.as_ref().map_or("", |i| i.TargetFullRelease.Version.as_str())
    }

    /// Whether to start a check now.
    fn begin_check(&mut self, manual: bool) -> bool {
        if manual {
            self.hidden = false;
        }
        if matches!(self.stage, Stage::Downloading(_) | Stage::Ready) {
            return false;
        }
        if manual {
            self.manual = true;
            self.stage = Stage::Checking;
        }
        !std::mem::replace(&mut self.checking, true)
    }

    fn end_check(&mut self, found: Found) {
        self.checking = false;
        let manual = std::mem::take(&mut self.manual);
        // Update was clicked while this ran.
        if matches!(self.stage, Stage::Downloading(_) | Stage::Ready) {
            return;
        }
        match found {
            Found::Update(info) => {
                let version = info.TargetFullRelease.Version.clone();
                let same = self.version() == version;
                self.info = Some(info);
                if manual || self.dismissed.as_ref() != Some(&version) {
                    // A failed download's message stays until it's dealt with.
                    if manual || !(same && matches!(self.stage, Stage::Failed { .. })) {
                        self.stage = Stage::Available;
                    }
                    self.hidden = false;
                }
            }
            Found::UpToDate(version) => {
                self.info = None;
                self.stage = if manual { Stage::UpToDate(version) } else { Stage::Idle };
            }
            Found::Failed(detail) if manual => {
                self.stage = Stage::Failed { title: "Couldn't check for updates".into(), detail, retry: Some(Retry::Check) };
            }
            Found::Unsupported if manual => {
                self.stage = Stage::Failed {
                    title: "This copy can't update itself".into(),
                    detail: "Install the latest release to update".into(),
                    retry: None,
                };
            }
            Found::Failed(detail) => eprintln!("gx: couldn't check for updates: {detail}"),
            Found::Unsupported => {}
        }
    }

    fn dismiss(&mut self) {
        self.hidden = true;
        // Closing "Checking…" leaves the check to finish quietly.
        self.manual = false;
        if matches!(self.stage, Stage::Available | Stage::Failed { .. }) && self.info.is_some() {
            self.dismissed = Some(self.version().to_owned());
        }
    }

    fn showing(&self) -> bool {
        !self.hidden && self.stage != Stage::Idle
    }
}

/// Velopack's install, update and uninstall hooks. It may apply an update that
/// was downloaded earlier and restart, so this runs before anything else.
pub fn init() {
    VelopackApp::build().run();
}

/// Check now and periodically, quietly unless there's an update.
pub fn start(cx: &mut App) {
    let mut updates = Updates::new();
    // Test hook, like the others: GX_SHOW=update-available, update-downloading,
    // update-ready or update-failed shows that notice and never checks.
    let preview = match std::env::var("GX_SHOW").as_deref() {
        Ok("update-available") => Some(Stage::Available),
        Ok("update-downloading") => Some(Stage::Downloading(45)),
        Ok("update-ready") => Some(Stage::Ready),
        Ok("update-failed") => Some(Stage::Failed {
            title: "Couldn't download the update".into(),
            detail: "Check your connection and try again".into(),
            retry: Some(Retry::Download),
        }),
        _ => None,
    };
    let previewing = preview.is_some();
    updates.preview = previewing;
    if let Some(stage) = preview {
        let mut info = UpdateInfo::default();
        info.TargetFullRelease.Version = "9.9.9".into();
        info.TargetFullRelease.Size = 12_000_000;
        updates.info = Some(Box::new(info));
        updates.stage = stage;
    }
    cx.set_global(updates);
    if previewing || manager().is_err() {
        return;
    }
    cx.spawn(async move |cx| loop {
        let Ok(result) = cx.update(|cx| run(false, cx)) else { break };
        // None: a check is already running, or there's an update in hand.
        let failed = match result {
            Some(done) => done.await,
            None => false,
        };
        cx.background_executor().timer(if failed { RETRY_INTERVAL } else { CHECK_INTERVAL }).await;
    })
    .detach();
}

/// The "Check for Updates…" command: always shows what it found.
pub fn check(cx: &mut App) {
    if let Some(done) = run(true, cx) {
        done.detach();
    }
}

fn manager() -> Result<UpdateManager, velopack::Error> {
    UpdateManager::new(GithubSource::new(RELEASES_REPO, None, false), None, None)
}

/// Start a check, unless one is running. The task says whether it failed.
fn run(manual: bool, cx: &mut App) -> Option<gpui::Task<bool>> {
    if cx.global::<Updates>().preview || !cx.global_mut::<Updates>().begin_check(manual) {
        return None;
    }
    // Its own thread: a stalled request can't be cancelled, and shouldn't
    // hold up the threads everything else shares.
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(fetch());
    });
    Some(cx.spawn(async move |cx| {
        let found = match gpui::FutureExt::with_timeout(rx.recv(), CHECK_TIMEOUT, cx.background_executor()).await {
            Ok(Ok(found)) => found,
            _ => Found::Failed("GitHub took too long to answer".into()),
        };
        let failed = matches!(found, Found::Failed(_));
        let _ = cx.update(|cx| cx.global_mut::<Updates>().end_check(found));
        failed
    }))
}

/// Blocking network work, kept off the UI thread.
fn fetch() -> Found {
    let Ok(manager) = manager() else { return Found::Unsupported };
    match manager.check_for_updates() {
        Ok(UpdateCheck::UpdateAvailable(info)) => Found::Update(info),
        Ok(UpdateCheck::NoUpdateAvailable | UpdateCheck::RemoteIsEmpty) => Found::UpToDate(manager.get_current_version_as_string()),
        Err(error) => Found::Failed(error.to_string()),
    }
}

fn download(cx: &mut App) {
    let updates = cx.global_mut::<Updates>();
    if updates.preview || matches!(updates.stage, Stage::Downloading(_) | Stage::Ready) {
        return;
    }
    let Some(info) = updates.info.clone() else { return };
    updates.stage = Stage::Downloading(0);
    let (progress_tx, progress) = mpsc::channel();
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let result = manager().and_then(|m| m.download_updates(&info, Some(progress_tx))).map_err(|e| e.to_string());
        let _ = tx.send_blocking(result);
    });
    cx.spawn(async move |cx| {
        let mut shown = 0;
        loop {
            let mut latest = shown;
            let done = loop {
                match progress.try_recv() {
                    // A delta that doesn't apply starts over as a full download.
                    Ok(p) => latest = p.clamp(0, 100),
                    Err(TryRecvError::Empty) => break false,
                    Err(TryRecvError::Disconnected) => break true,
                }
            };
            if done {
                break;
            }
            if latest != shown {
                shown = latest;
                let _ = cx.update(|cx| cx.global_mut::<Updates>().stage = Stage::Downloading(shown));
            }
            cx.background_executor().timer(Duration::from_millis(100)).await;
        }
        let result = rx.recv().await.unwrap_or_else(|_| Err("The download stopped".into()));
        let _ = cx.update(|cx| {
            let updates = cx.global_mut::<Updates>();
            // Worth showing again even if the progress was closed.
            updates.hidden = false;
            updates.stage = match result {
                Ok(()) => Stage::Ready,
                Err(detail) => {
                    eprintln!("gx: couldn't download the update: {detail}");
                    Stage::Failed { title: "Couldn't download the update".into(), detail, retry: Some(Retry::Download) }
                }
            };
        });
    })
    .detach();
}

/// Quit, install the downloaded update and open gx again.
fn restart(cx: &mut App) {
    let updates = cx.global::<Updates>();
    let Some(info) = updates.info.clone().filter(|_| !updates.preview) else { return };
    let args: Vec<String> = std::env::args().skip(1).collect();
    match manager().and_then(|m| m.wait_exit_then_apply_updates(&*info, false, true, args)) {
        // The updater waits for this process to exit, then swaps and relaunches.
        Ok(()) => cx.quit(),
        Err(error) => {
            cx.global_mut::<Updates>().stage =
                Stage::Failed { title: "Couldn't install the update".into(), detail: error.to_string(), retry: Some(Retry::Download) };
        }
    }
}

/// Whether the notice is up.
pub fn showing(cx: &App) -> bool {
    cx.try_global::<Updates>().is_some_and(Updates::showing)
}

/// The notice's top left corner: the window's bottom right, or the nearest
/// spot up or left of it that's clear of `pages`. Those are native web views,
/// which would hide anything gx draws under them.
fn spot(window: (f32, f32), size: (f32, f32), zoom: f32, pages: &[Rect]) -> (f32, f32) {
    let gap = GAP * zoom;
    let corner = ((window.0 - size.0 - gap).max(0.), (window.1 - size.1 - BOTTOM * zoom).max(0.));
    let mut xs = vec![corner.0];
    let mut ys = vec![corner.1];
    for p in pages {
        xs.push(p.x - size.0 - gap);
        ys.push(p.y - size.1 - gap);
    }
    let clear = |x: f32, y: f32| pages.iter().all(|p| x + size.0 <= p.x || x >= p.x + p.w || y + size.1 <= p.y || y >= p.y + p.h);
    let away = |(x, y): &(f32, f32)| (corner.0 - x) + (corner.1 - y);
    xs.iter()
        .flat_map(|x| ys.iter().map(move |y| (*x, *y)))
        .filter(|&(x, y)| x >= 0. && y >= TOP * zoom && x <= corner.0 && y <= corner.1 && clear(x, y))
        .min_by(|a, b| away(a).total_cmp(&away(b)))
        .unwrap_or(corner)
}

/// The notice, when there's something to say.
pub fn render_notice(window: (f32, f32), pages: &[Rect], cx: &App) -> Option<AnyElement> {
    let updates = cx.try_global::<Updates>().filter(|u| u.showing())?;
    type Click = fn(&mut App);
    let version = updates.version();
    let (title, detail, action): (String, String, Option<(&'static str, Click)>) = match &updates.stage {
        Stage::Idle => return None,
        Stage::Checking => ("Checking for updates…".into(), "This takes a few seconds".into(), None),
        Stage::UpToDate(v) => ("Vibe is up to date".into(), format!("Version {v} is the newest"), None),
        Stage::Available => {
            let size = updates.info.as_ref().map_or(0, |i| i.TargetFullRelease.Size);
            let size = if size > 0 { format!(" · up to {:.0} MB", (size as f64 / 1e6).max(1.)) } else { String::new() };
            ("An update is available".into(), format!("Vibe {version}{size}"), Some(("Update", download)))
        }
        Stage::Downloading(p) => (format!("Downloading Vibe {version}"), format!("{p}%"), None),
        Stage::Ready => (format!("Vibe {version} is ready"), "Restart to finish updating".into(), Some(("Restart", restart))),
        Stage::Failed { title, detail, retry } => {
            let action: Option<(&'static str, Click)> = retry.map(|r| match r {
                Retry::Check => ("Try again", check as Click),
                Retry::Download => ("Try again", download as Click),
            });
            (title.clone(), detail.clone(), action)
        }
    };
    let failed = matches!(updates.stage, Stage::Failed { .. });
    let percent = match updates.stage {
        Stage::Downloading(p) => Some(p),
        _ => None,
    };
    let zoom = crate::theme::zoom();
    let width = (WIDTH * zoom).min((window.0 - 2. * GAP * zoom).max(0.));
    let (x, y) = spot(window, (width, HEIGHT * zoom), zoom, pages);
    let line = || div().overflow_hidden().whitespace_nowrap().text_ellipsis();

    let card = div()
        .id("update-notice")
        .absolute()
        .left(gpui::px(x))
        .top(gpui::px(y))
        .w(gpui::px(width))
        .h(px(HEIGHT))
        .pl_3()
        .pr_2()
        .flex()
        .items_center()
        .gap_2p5()
        .rounded_xl()
        .overflow_hidden()
        .bg(rgb(0xffffff))
        .border_1()
        .border_color(rgba(0x0000001a))
        .shadow_lg()
        .font_family(".SystemUIFont")
        .occlude()
        // Clicks here shouldn't reach the pane behind.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(line_icon("icons/update.svg", if failed { DANGER } else { ACCENT }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(line().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(rgb(INK)).child(SharedString::from(title)))
                .child(line().text_size(px(11.5)).text_color(rgb(MUTED)).child(SharedString::from(detail))),
        )
        .children(action.map(|(label, click)| {
            div()
                .id("update-action")
                .flex_none()
                .px_3()
                .py_1()
                .rounded_md()
                .bg(rgb(ACCENT))
                .text_size(px(12.))
                .text_color(rgb(0xffffff))
                .cursor_pointer()
                .hover(|s| s.opacity(0.88))
                .child(label)
                .on_click(move |_, _, cx| click(cx))
        }))
        .child(
            div()
                .id("update-close")
                .flex_none()
                .size(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(rgb(HOVER_BG)))
                .child(line_icon("icons/close.svg", MUTED))
                .on_click(|_, _, cx| cx.global_mut::<Updates>().dismiss()),
        )
        .children(percent.map(|p| {
            div().absolute().left_0().bottom_0().h(px(2.)).w(gpui::relative(p as f32 / 100.)).bg(rgb(ACCENT))
        }));
    Some(card.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(version: &str) -> Found {
        let mut info = UpdateInfo::default();
        info.TargetFullRelease.Version = version.into();
        Found::Update(Box::new(info))
    }

    #[test]
    fn closed_notice_returns_only_for_a_newer_version_or_when_asked() {
        let mut u = Updates::new();
        assert!(u.begin_check(false));
        assert!(!u.showing());
        u.end_check(update("1.0.1"));
        assert!(u.showing());
        u.dismiss();

        assert!(u.begin_check(false));
        u.end_check(update("1.0.1"));
        assert!(!u.showing());

        assert!(u.begin_check(false));
        u.end_check(update("1.0.2"));
        assert!(u.showing() && u.version() == "1.0.2");

        u.dismiss();
        assert!(u.begin_check(true));
        u.end_check(update("1.0.2"));
        assert!(u.showing() && u.stage == Stage::Available);
    }

    #[test]
    fn only_checks_the_user_asked_for_report_failures() {
        let mut u = Updates::new();
        assert!(u.begin_check(false));
        u.end_check(Found::Failed("offline".into()));
        assert!(!u.showing());

        // Asked for while a quiet check is running: that one answers.
        assert!(u.begin_check(false));
        assert!(!u.begin_check(true));
        assert_eq!(u.stage, Stage::Checking);
        u.end_check(Found::Failed("offline".into()));
        assert!(matches!(&u.stage, Stage::Failed { retry: Some(Retry::Check), .. }));

        // Each check can be followed by another.
        assert!(u.begin_check(true));
        u.end_check(Found::UpToDate("1.0.0".into()));
        assert_eq!(u.stage, Stage::UpToDate("1.0.0".into()));
    }

    #[test]
    fn a_check_never_interrupts_a_download() {
        let mut u = Updates::new();
        assert!(u.begin_check(false));
        u.end_check(update("1.0.1"));
        assert!(u.begin_check(false));
        u.stage = Stage::Downloading(30);
        u.end_check(update("1.0.2"));
        assert_eq!((u.stage.clone(), u.version()), (Stage::Downloading(30), "1.0.1"));
        // Asking again brings a closed notice back.
        u.dismiss();
        assert!(!u.begin_check(true));
        assert!(u.showing());
    }

    #[test]
    fn closing_the_checking_notice_still_lets_an_update_show() {
        let mut u = Updates::new();
        assert!(u.begin_check(true));
        u.dismiss();
        u.end_check(update("1.0.1"));
        assert!(u.showing());
    }

    #[test]
    fn notice_keeps_clear_of_web_pages() {
        let (window, size) = ((1200., 800.), (340., 56.));
        let corner = (1200. - 340. - GAP, 800. - 56. - BOTTOM);
        assert_eq!(spot(window, size, 1., &[]), corner);
        // A page on the left is already out of the way.
        assert_eq!(spot(window, size, 1., &[Rect { x: 12., y: 80., w: 400., h: 700. }]), corner);
        // One on the right, then one along the bottom.
        assert_eq!(spot(window, size, 1., &[Rect { x: 700., y: 80., w: 488., h: 708. }]), (700. - 340. - GAP, corner.1));
        assert_eq!(spot(window, size, 1., &[Rect { x: 12., y: 560., w: 1176., h: 228. }]), (corner.0, 560. - 56. - GAP));
        // Nowhere to go: the corner.
        assert_eq!(spot(window, size, 1., &[Rect { x: 0., y: 0., w: 1200., h: 800. }]), corner);
    }
}
