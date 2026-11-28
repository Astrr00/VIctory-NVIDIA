//! Discord Rich Presence (on by default with this tree's Discord application,
//! [`APP`]; `VICTORY_DISCORD_APP=<application id>` for another, `=0` off):
//! the game's name and icon in the user's Discord profile, with what the
//! layer knows below it (menu or world, upscaler, frame generation, frame
//! rate) and the time played.
//!
//! The name is the one of the Discord application in the Discord Developer
//! Portal; the icon is an art asset uploaded there (`VICTORY_DISCORD_ICON=<asset
//! key>`, default `icon`). Nothing of the title is sent or kept here.
//!
//! Discord's local IPC: a named pipe `\\.\pipe\discord-ipc-N` (N 0 to 9), each
//! message an opcode (u32 LE), a length (u32 LE) and JSON. Opcode 0 is the
//! handshake with the application id, opcode 1 a command (`SET_ACTIVITY`).
//! Every message gets an answer, read and dropped here. Discord takes at most
//! about five updates in twenty seconds: one is sent when the text changes,
//! at most every fifteen seconds. When Discord is not running, or goes away,
//! it is looked for again every thirty seconds. Discord clears the presence
//! itself when the pipe closes with the process.

use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// This tree's Discord application (its name and its `icon` asset are what
/// Discord shows); `VICTORY_DISCORD_APP` names another, `0` turns the
/// presence off. An application id is not a secret.
const APP: &str = "1576319461319774308";

/// What the frame-rate line last said: frames a second, and whether the
/// frames are the world's (many draws) rather than a menu's or a loading
/// screen's.
static NOW: Mutex<(f64, bool)> = Mutex::new((0.0, false));

/// The frame-rate line's numbers (every five seconds); starts the presence
/// thread the first time, if asked for.
pub(crate) fn frame(fps: f64, draws: f64) {
    /// Draws a frame from which a frame is taken for the world's (the
    /// layer's statistics use the same mark).
    const WORLD: f64 = 1000.0;
    *NOW.lock().unwrap_or_else(|e| e.into_inner()) = (fps, draws >= WORLD);
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let app = match std::env::var("VICTORY_DISCORD_APP") {
        Err(_) => APP.to_owned(),
        Ok(v) if v.trim().is_empty() || v.trim() == "0" => return,
        Ok(v) => v.trim().to_owned(),
    };
    let started = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if std::thread::Builder::new().name("victory-presence".into()).spawn(move || run(&app, started)).is_err() {
        tracing::warn!("Discord Rich Presence: no thread for it");
    }
}

/// The two lines under the game's name: what is on screen, and how it runs.
fn lines(fps: f64, world: bool) -> (String, String) {
    let details = if world { "In der Spielwelt" } else { "Im Menü oder Ladebildschirm" }.to_owned();
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let mut parts = Vec::new();
    if env("VICTORY_DLSS") == "1" {
        let mode = env("VICTORY_DLSS_MODE");
        let mut chars = mode.chars();
        let mode = chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default();
        parts.push(format!("DLSS {mode}").trim_end().to_owned());
    }
    if env("VICTORY_FSR_FRAMEGEN") == "1" && env("VICTORY_FRAMEGEN_X").parse::<u32>().is_ok_and(|x| x >= 2) {
        parts.push(format!("FSR 3 {}x", env("VICTORY_FRAMEGEN_X")));
    }
    if world && fps > 0.0 {
        parts.push(format!("{fps:.0} fps"));
    }
    (details, parts.join(" · "))
}

/// The presence thread: connects, then sends the lines when they change.
fn run(app: &str, started: u64) {
    let icon = std::env::var("VICTORY_DISCORD_ICON").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| "icon".into());
    let mut pipe: Option<std::fs::File> = None;
    let mut sent = (String::new(), String::new());
    let mut nonce = 0u64;
    loop {
        if pipe.is_none() {
            pipe = connect(app);
            if pipe.is_none() {
                std::thread::sleep(Duration::from_secs(30));
                continue;
            }
            tracing::info!("Discord Rich Presence: connected");
            sent = (String::new(), String::new());
        }
        let (fps, world) = *NOW.lock().unwrap_or_else(|e| e.into_inner());
        let now = lines(fps, world);
        if now != sent {
            nonce += 1;
            let activity = activity_json(&now.0, &now.1, started, &icon, std::process::id(), nonce);
            if pipe.as_mut().is_some_and(|p| exchange(p, 1, &activity).is_ok()) {
                sent = now;
            } else {
                tracing::info!("Discord Rich Presence: Discord went away; looked for again");
                pipe = None;
                continue;
            }
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

/// The first Discord pipe that takes the handshake.
fn connect(app: &str) -> Option<std::fs::File> {
    (0..10).find_map(|n| {
        let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{n}")).ok()?;
        let hello = format!("{{\"v\":1,\"client_id\":\"{}\"}}", escaped(app));
        exchange(&mut pipe, 0, &hello).ok()?;
        Some(pipe)
    })
}

/// Sends one message and reads (and drops) Discord's answer to it.
fn exchange(pipe: &mut std::fs::File, op: u32, json: &str) -> std::io::Result<()> {
    pipe.write_all(&message(op, json))?;
    let mut head = [0u8; 8];
    pipe.read_exact(&mut head)?;
    let (answer, len) = (u32::from_le_bytes([head[0], head[1], head[2], head[3]]), u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
    let mut body = vec![0u8; len as usize];
    pipe.read_exact(&mut body)?;
    // Opcode 2: Discord closes the connection (a wrong application id, for one).
    if answer == 2 {
        tracing::warn!(answer = %String::from_utf8_lossy(&body), "Discord Rich Presence: refused");
        return Err(std::io::ErrorKind::ConnectionRefused.into());
    }
    Ok(())
}

/// One IPC message: opcode, length, JSON.
fn message(op: u32, json: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + json.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(json.as_bytes());
    out
}

/// The `SET_ACTIVITY` command.
fn activity_json(details: &str, state: &str, started: u64, icon: &str, pid: u32, nonce: u64) -> String {
    let state = if state.is_empty() { String::new() } else { format!(",\"state\":\"{}\"", escaped(state)) };
    format!(
        "{{\"cmd\":\"SET_ACTIVITY\",\"args\":{{\"pid\":{pid},\"activity\":{{\"details\":\"{}\"{state},\
         \"timestamps\":{{\"start\":{started}}},\"assets\":{{\"large_image\":\"{}\",\"large_text\":\"VIctory\"}}}}}},\"nonce\":\"{nonce}\"}}",
        escaped(details),
        escaped(icon)
    )
}

/// `text` as the inside of a JSON string.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(escaped(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(escaped("x\ny"), "x\\u000ay");
        assert_eq!(escaped("Menü · 30 fps"), "Menü · 30 fps");
    }

    #[test]
    fn a_message_has_opcode_and_length_first() {
        let m = message(1, "{}");
        assert_eq!(m, [1, 0, 0, 0, 2, 0, 0, 0, b'{', b'}']);
    }

    #[test]
    fn the_activity_is_one_json_object() {
        let json = activity_json("In der Spielwelt", "DLSS Quality · 30 fps", 1_700_000_000, "icon", 42, 7);
        assert!(json.starts_with("{\"cmd\":\"SET_ACTIVITY\",\"args\":{\"pid\":42,\"activity\":{\"details\":\"In der Spielwelt\""));
        assert!(json.contains("\"state\":\"DLSS Quality · 30 fps\""));
        assert!(json.contains("\"timestamps\":{\"start\":1700000000}"));
        assert!(json.ends_with(",\"nonce\":\"7\"}"));
        assert_eq!(json.matches('{').count(), json.matches('}').count());
        // No state line: the key is left out, not sent empty (Discord refuses an empty one).
        assert!(!activity_json("Im Menü", "", 0, "icon", 1, 1).contains("\"state\""));
    }

    /// Against the Discord running on this PC: `cargo test -p victory-gpu presence_live --
    /// --ignored --nocapture` shows a presence for 30 seconds.
    #[test]
    #[ignore = "needs Discord running"]
    fn presence_live() {
        let app = std::env::var("VICTORY_DISCORD_APP").unwrap_or_else(|_| APP.to_owned());
        let mut pipe = connect(&app).expect("no Discord pipe took the handshake");
        let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let json = activity_json("In der Spielwelt", "DLSS Quality · 24 fps", started, "icon", std::process::id(), 1);
        exchange(&mut pipe, 1, &json).expect("SET_ACTIVITY");
        std::thread::sleep(Duration::from_secs(30));
    }
}
