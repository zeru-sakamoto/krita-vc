//! Opt-in Discord status ("Playing Krita Version Control" with the app's logo).
//!
//! Talks only to the Discord client already running on this machine, over its local IPC pipe;
//! the app itself makes no network call. Discord then shows the status to the user's friends,
//! which is why it's off by default and the frontend (`src/lib/discordPresence.tsx`) only turns
//! it on when the user does. The status carries the app name, logo and an elapsed timer, never
//! an artwork name or path.
//!
//! One background thread owns the connection. Every IPC call blocks (the Windows pipe is
//! synchronous), so nothing here may run on the async runtime or the UI thread: the command just
//! posts the wanted state down a channel and returns.

use discord_rich_presence::{activity, DiscordIpc, DiscordIpcClient};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The "Krita Version Control" application in the Discord Developer Portal. Public by design:
/// every Rich Presence client ships its id.
const CLIENT_ID: &str = "1578414760272330813";
/// The logo, by URL: the Discord application's own icon on Discord's CDN, which the status image
/// accepts directly (Discord proxies it). Used instead of an Art Asset key because the app has
/// none, and the logo is below Art Assets' 512x512 minimum. The hash in the path changes if the
/// icon is ever replaced in the Developer Portal, so update it then; a stale URL just shows no logo.
const LOGO_ASSET: &str = "https://cdn.discordapp.com/app-icons/1578414760272330813/bdcad44cc76eeba5800bc478e509e9e5.png?size=512";
const LOGO_TEXT: &str = "Krita Version Control";

/// How often the thread checks in while enabled: retries a connection when Discord wasn't
/// running, and refreshes the status so a Discord restart is noticed (the write fails and the
/// next tick reconnects). Discord allows 5 SET_ACTIVITY calls per 20 s, far above this.
const TICK: Duration = Duration::from_secs(30);

static WORKER: OnceLock<Mutex<Sender<bool>>> = OnceLock::new();

/// Turn the status on or off. Cheap and non-blocking; starts the worker on first use.
pub fn set_enabled(enabled: bool) {
    // Off is the default and the frontend sends it on every launch; with nothing running there
    // is nothing to turn off, so don't start a thread for it.
    if !enabled && WORKER.get().is_none() {
        return;
    }
    let tx = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("discord-presence".into())
            .spawn(move || run(rx))
            .expect("spawn discord-presence thread");
        Mutex::new(tx)
    });
    if let Ok(tx) = tx.lock() {
        let _ = tx.send(enabled);
    }
}

fn run(rx: mpsc::Receiver<bool>) {
    // The timer counts from launch, not from when the toggle was flipped, so it reads as
    // "how long the app has been open".
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut enabled = false;
    let mut client: Option<DiscordIpcClient> = None;

    loop {
        match rx.recv_timeout(TICK) {
            Ok(v) => enabled = v,
            Err(RecvTimeoutError::Timeout) => {}
            // The app is shutting down. Discord clears the status itself when the pipe closes.
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if !enabled {
            if let Some(mut c) = client.take() {
                let _ = c.clear_activity();
                let _ = c.close();
            }
            continue;
        }

        if client.is_none() {
            // Discord not running (or not installed) is the normal case, not an error: stay
            // quiet and try again next tick.
            let mut c = DiscordIpcClient::new(CLIENT_ID);
            if c.connect().is_ok() {
                client = Some(c);
            }
        }
        if let Some(c) = client.as_mut() {
            if publish(c, started).is_err() {
                client = None;
            }
        }
    }
}

fn publish(
    client: &mut DiscordIpcClient,
    started: i64,
) -> Result<(), discord_rich_presence::error::Error> {
    let status = activity::Activity::new()
        .assets(
            activity::Assets::new()
                .large_image(LOGO_ASSET)
                .large_text(LOGO_TEXT),
        )
        .timestamps(activity::Timestamps::new().start(started));
    client.set_activity(status)?;
    // Read Discord's reply. The crate doesn't, and replies left unread pile up in the pipe on
    // every refresh until Discord's writes stall.
    client.recv()?;
    Ok(())
}
