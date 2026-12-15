//! UI page and per-frame playback bridge for BitChord LAN Connect.

use std::time::Duration;

use egui::{Color32, CornerRadius, Rect, RichText, Sense, Ui, pos2, vec2};

use super::pages::{divider, page_title, section_label, setting_row, settings_card, toggle};
use super::widgets::pill;
use super::{App, Repeat};
use crate::connect::{
    ConnectCommand, ConnectHost, ConnectSnapshot, PublishedWindow, REPEAT_ALL, REPEAT_OFF,
    REPEAT_ONE,
};
use crate::model::Track;
use crate::theme::{self, icon};

pub struct ConnectUi {
    pub host: ConnectHost,
    name_input: String,
    pin_input: String,
    pin_feedback: Option<(String, bool)>,
    qr_cache: Option<(String, usize, Vec<bool>)>,
}

/// How many phone commands one frame applies before leaving the rest queued: a phone
/// flooding controls must not hold local input and rendering hostage behind its backlog.
const COMMANDS_PER_FRAME: usize = 8;

impl ConnectUi {
    pub fn new(backend: &crate::backend::Backend) -> Self {
        let mut host = ConnectHost::new(backend.data_dir().to_owned(), backend.wake_arc());
        let snap = host.snapshot();
        if snap.enabled {
            // A failed startup stays in last_error for the status line; the toggle is
            // saved off, so retrying is one click, not a detour through off first.
            let _ = host.start(backend);
        }
        Self {
            host,
            name_input: snap.device_name,
            pin_input: snap.pin,
            pin_feedback: None,
            qr_cache: None,
        }
    }

    pub fn active_remote_name(&self) -> Option<String> {
        self.host.snapshot().connected_clients.first().map(|c| c.client_name.clone())
    }
}

/// Runs once per frame in `App::update`: executes incoming phone commands and broadcasts
/// local playback/queue changes back to connected Android clients.
pub fn tick(app: &mut App, ctx: &egui::Context) {
    if !app.connect.host.is_running() {
        // Discard any residual commands from a stopped run and skip per-frame sampling.
        let _ = app.connect.host.take_commands();
        return;
    }

    // A bounded slice per frame, and a follow-up frame whenever the backlog isn't
    // empty, so the work is spread instead of landing on one frame all at once.
    let cmds = app.connect.host.take_commands_bounded(COMMANDS_PER_FRAME);
    for cmd in cmds {
        apply_command(app, cmd);
    }
    if app.connect.host.has_pending_commands() {
        ctx.request_repaint();
    }

    let has_clients = app.connect.host.has_connected_clients();
    let is_playing = app.playing();
    let buffering = app.buffering;
    // A natural handoff keeps the outgoing song on screen after the audio position has
    // switched to the incoming one: the track and its clock come from the same side of
    // it, or the phone pairs the outgoing song with the incoming timer.
    let hold = app.mix_hold();
    let shown = hold.map(|h| h.track.clone()).or_else(|| app.shown().cloned());
    let pos_ms = app
        .resume_at
        .unwrap_or_else(|| if hold.is_some() { app.audio.status.outgoing_position() } else { app.audio.status.position_smooth() })
        .as_millis() as i64;
    let dur_ms = hold
        .map(|h| (h.total * 1000.0) as i64)
        .or_else(|| app.audio.status.duration().map(|d| d.as_millis() as i64))
        .or_else(|| shown.as_ref().and_then(|t| t.duration).map(|s| s as i64 * 1000))
        .unwrap_or(0);
    let volume = app.audio.volume();
    let repeat_mode = match app.queue.repeat {
        Repeat::Off => REPEAT_OFF,
        Repeat::One => REPEAT_ONE,
        Repeat::All => REPEAT_ALL,
    };
    let shuffle = app.queue.shuffled();

    app.connect.host.publish_playback(
        &app.queue.tracks,
        app.queue.index,
        shown.as_ref(),
        is_playing,
        buffering,
        pos_ms,
        dur_ms,
        volume,
        repeat_mode,
        shuffle,
    );

    if has_clients && (is_playing || buffering) {
        ctx.request_repaint_after(Duration::from_secs(2));
    }
}

fn apply_command(app: &mut App, cmd: ConnectCommand) {
    match cmd {
        ConnectCommand::Play => {
            if !app.playing() && !app.buffering {
                app.toggle();
            }
        }
        ConnectCommand::Pause => {
            if app.playing() {
                app.toggle();
            } else if app.buffering {
                if app.jam.active() {
                    app.jam.intent = Some(false);
                }
                let at = app.resume_at.unwrap_or_else(|| app.audio.status.position());
                app.hold_paused_at(at, true);
            }
        }
        ConnectCommand::TogglePlayPause => {
            if app.buffering && !app.playing() {
                if app.jam.active() {
                    app.jam.intent = Some(false);
                }
                let at = app.resume_at.unwrap_or_else(|| app.audio.status.position());
                app.hold_paused_at(at, true);
            } else {
                app.toggle();
            }
        }
        ConnectCommand::Stop => {
            if app.jam.locked() {
                if app.playing() {
                    app.toggle();
                } else if app.buffering {
                    app.jam.intent = Some(false);
                    let at = app.resume_at.unwrap_or_else(|| app.audio.status.position());
                    app.hold_paused_at(at, true);
                }
                return;
            }
            if app.jam.active() {
                app.jam.intent = Some(false);
                app.jam.pending_seek = Some(0);
            }
            app.hold_paused_at(Duration::ZERO, true);
        }
        ConnectCommand::Seek(ms) => {
            if app.jam.locked() {
                return;
            }
            app.seek_to(Duration::from_millis(ms.max(0) as u64));
        }
        ConnectCommand::Next => {
            app.next();
        }
        ConnectCommand::Previous => {
            app.prev();
        }
        ConnectCommand::SetVolume(v) => {
            app.audio.set_volume(v.clamp(0.0, 1.0));
        }
        ConnectCommand::SetRepeat(mode) => {
            if app.jam.locked() {
                return;
            }
            app.queue.repeat = match mode.to_ascii_uppercase().as_str() {
                "ONE" => Repeat::One,
                "ALL" => Repeat::All,
                _ => Repeat::Off,
            };
        }
        ConnectCommand::SetShuffle(want) => {
            if app.queue.shuffled() != want {
                app.shuffle_toggle();
            }
        }
        ConnectCommand::LoadQueue { tracks, index, position_ms, play, repeat_mode } => {
            if app.jam.locked() || tracks.is_empty() {
                return;
            }
            let existing: std::collections::HashMap<String, Track> = app
                .queue
                .tracks
                .iter()
                .map(|t| (t.id.clone(), t.clone()))
                .collect();
            let mut songs: Vec<Track> = tracks
                .into_iter()
                .map(|wire| {
                    if let Some(known) = existing.get(&wire.video_id) {
                        known.clone()
                    } else {
                        wire.into_track()
                    }
                })
                .collect();
            let mut safe_index = index.min(songs.len().saturating_sub(1));
            // The phone's queue is a new selection, so the explicit filter takes it as the
            // Replace path takes a played list — the row it picks isn't playing here to
            // be exempted — with the same index shift, and an all-explicit queue is
            // refused rather than emptied.
            if app.queue.hide_explicit {
                safe_index = songs.iter().take(safe_index).filter(|t| !t.explicit).count();
                songs.retain(|t| !t.explicit);
                if songs.is_empty() {
                    app.connect.host.force_resync();
                    return;
                }
                // The count can name a slot past the filtered tail — the row the phone
                // picked was explicit — and adopt doesn't clamp, so the last clean
                // song plays, the way replace clamps its own selection.
                safe_index = safe_index.min(songs.len() - 1);
            }
            app.drop_pending_play();
            // The phone's queue is unrelated to what was playing: the source card that
            // was active belongs to the old queue, and its pill must not toggle this one.
            app.queue_source = None;
            app.played_title = None;
            app.queue.adopt(songs, safe_index, None);
            app.connect.host.invalidate_published_window();
            if let Some(mode) = repeat_mode {
                app.queue.repeat = match mode.to_ascii_uppercase().as_str() {
                    "ONE" => Repeat::One,
                    "ALL" => Repeat::All,
                    _ => Repeat::Off,
                };
            }
            let at = Duration::from_millis(position_ms.max(0) as u64);
            if play {
                app.play_current_at(at, true);
            } else {
                app.hold_paused_at(at, false);
            }
        }
        ConnectCommand::UpdateUpcoming { tracks, window_rev } => {
            if app.jam.locked() {
                return;
            }
            let Some(cur_idx) = app.queue.index else { return };
            // The revision check is the cheap one: a stale edit must not pay for cloning
            // the whole queue before it is turned away.
            if published_window_stale(app.connect.host.published_window(), window_rev) {
                app.connect.host.force_resync();
                return;
            }
            let existing: std::collections::HashMap<String, Track> = app
                .queue
                .tracks
                .iter()
                .map(|t| (t.id.clone(), t.clone()))
                .collect();
            let upcoming: Vec<Track> = tracks
                .into_iter()
                .map(|wire| {
                    if let Some(known) = existing.get(&wire.video_id) {
                        known.clone()
                    } else {
                        wire.into_track()
                    }
                })
                .collect();
            if !apply_upcoming_edit(
                &mut app.queue.tracks,
                cur_idx,
                app.connect.host.published_window(),
                window_rev,
                upcoming,
            ) {
                app.connect.host.force_resync();
                return;
            }
            app.connect.host.invalidate_published_window();
            // The edit is the new order: shuffle is off by it, and a playlist still
            // loading behind must not shuffle its pages into that order.
            app.queue.shuffle_off();
            // The splice can remove the staged next track: re-check staging now so the
            // gapless decoder doesn't start it before the next frame's own check.
            app.sync_staged();
            app.prefetch_next();
        }
        ConnectCommand::JumpTo { video_id, index, window_rev, position_ms, play } => {
            if app.jam.locked() {
                return;
            }
            // An index-only jump is a position in the queue as the phone last saw it:
            // the revision it was aimed at has to still be the advertised one, or the
            // same index now names a different song. An ID-based lookup finds its own
            // track wherever it landed.
            if video_id.is_empty() && published_window_stale(app.connect.host.published_window(), window_rev) {
                app.connect.host.force_resync();
                return;
            }
            let Some(target_idx) = resolve_jump_target(
                &app.queue.tracks,
                app.connect.host.published_window(),
                &video_id,
                index,
            ) else {
                app.connect.host.force_resync();
                return;
            };
            app.drop_pending_play();
            app.queue.index = Some(target_idx);
            let at = Duration::from_millis(position_ms.max(0) as u64);
            if play {
                app.play_current_at(at, true);
            } else {
                app.hold_paused_at(at, false);
            }
        }
    }
}

/// The revision a phone edited against is no longer the advertised one (or nothing is
/// advertised): the edit cannot be applied without guessing at the queue's state.
fn published_window_stale(window: Option<&PublishedWindow>, expected_rev: Option<u64>) -> bool {
    match window {
        Some(win) => expected_rev != Some(win.revision),
        None => true,
    }
}

/// Returns `true` only when the live desktop queue still matches the span and ordered IDs
/// captured in `win`.
fn window_matches_live(tracks: &[Track], win: &PublishedWindow) -> bool {
    if win.total_len != tracks.len() {
        return false;
    }
    let Some(win_end) = win.start.checked_add(win.len) else {
        return false;
    };
    if win_end > tracks.len() || win.len != win.window_ids.len() {
        return false;
    }
    tracks[win.start..win_end]
        .iter()
        .map(|t| t.id.as_str())
        .eq(win.window_ids.iter().map(String::as_str))
}

/// Applies `UpdateUpcoming` strictly to the upcoming span that was advertised to the phone,
/// preserving any unseen suffix beyond the published window. Requires the echoed `windowRev`
/// to match the current publication and the live queue to match the advertised window.
fn apply_upcoming_edit(
    tracks: &mut Vec<Track>,
    cur_idx: usize,
    window: Option<&PublishedWindow>,
    expected_rev: Option<u64>,
    upcoming: Vec<Track>,
) -> bool {
    let Some(win) = window else { return false };
    if expected_rev != Some(win.revision) {
        return false;
    }
    if win.current_index != Some(cur_idx) || !window_matches_live(tracks, win) {
        return false;
    }
    let cur_id = tracks.get(cur_idx).map(|t| t.id.as_str());
    if cur_id != win.current_id.as_deref() {
        return false;
    }
    let win_end = win.start + win.len;
    if cur_idx < win.start || cur_idx >= win_end {
        return false;
    }
    tracks.splice((cur_idx + 1)..win_end, upcoming);
    true
}

/// Resolves a `JumpTo` request whose optional `wire_index` is in the published queue window's
/// index space. Rejects index-only requests when no published window exists or when the live
/// queue rows have diverged from that window, and rejects requests naming a `video_id` that is
/// no longer present in the queue.
fn resolve_jump_target(
    tracks: &[Track],
    window: Option<&PublishedWindow>,
    video_id: &str,
    wire_index: Option<usize>,
) -> Option<usize> {
    let Some(win) = window else {
        if video_id.is_empty() {
            return None;
        }
        return tracks.iter().position(|t| t.id == video_id);
    };
    let win_start = win.start.min(tracks.len());
    let win_end = (win.start + win.len).min(tracks.len());
    let mapped = wire_index.and_then(|rel| {
        let abs = win_start.checked_add(rel)?;
        (abs < win_end).then_some(abs)
    });

    if video_id.is_empty() {
        return window_matches_live(tracks, win).then_some(mapped).flatten();
    }
    if let Some(abs) = mapped
        && tracks[abs].id == video_id
    {
        return Some(abs);
    }
    // Search within the advertised window first, then the full queue if the track shifted.
    tracks[win_start..win_end]
        .iter()
        .position(|t| t.id == video_id)
        .map(|rel| win_start + rel)
        .or_else(|| tracks.iter().position(|t| t.id == video_id))
}

/// Settings › Connect (LAN Remote) page.
pub fn page(app: &mut App, ui: &mut Ui) {
    let snap = app.connect.host.snapshot();
    let avail = ui.available_width();
    let w = avail.min(720.0);

    ui.horizontal(|ui| {
        ui.add_space(((avail - w) / 2.0).max(0.0));
        ui.vertical(|ui| {
            ui.set_width(w);
            page_title(ui, "Connect (LAN Remote)");
            ui.add_space(4.0);
            dim(
                ui,
                "Control playback on this PC from BitChord Android over your local Wi-Fi or Tailscale VPN. Audio stays local on PC.",
            );
            ui.add_space(12.0);

            host_controls_card(app, ui, &snap);
            ui.add_space(14.0);

            if snap.enabled {
                pairing_card(app, ui, &snap);
                ui.add_space(14.0);
            }

            paired_devices_card(app, ui, &snap);
        });
    });
}

fn host_controls_card(app: &mut App, ui: &mut Ui, snap: &ConnectSnapshot) {
    let status_line = if let Some(err) = &snap.last_error {
        format!("Error: {err}")
    } else if !snap.enabled {
        "Remote control is disabled.".to_owned()
    } else if snap.running {
        let host = snap.primary_address().unwrap_or("0.0.0.0");
        let mdns = if snap.mdns_active { "mDNS active" } else { "manual IP only" };
        format!("Listening on {host}:{} · {mdns}", snap.port)
    } else {
        "Starting server…".to_owned()
    };

    settings_card(ui, |ui| {
        let mut enabled = snap.enabled;
        setting_row(ui, "Allow remote control on local network", Some(&status_line), |ui| {
            if toggle(ui, &mut enabled, "Allow remote control on local network").changed() {
                match app.connect.host.set_enabled(enabled, &app.backend) {
                    Ok(()) => {
                        let next = app.connect.host.snapshot();
                        if !next.pin.is_empty() {
                            app.connect.pin_input = next.pin;
                        }
                    }
                    Err(err) => app.toast(format!("Connect could not start: {err}")),
                }
            }
        });
        divider(ui);
        setting_row(
            ui,
            "PC name shown on Android",
            Some("How this computer appears in BitChord Android's Audio Output & Connect screens."),
            |ui| {
                ui.horizontal(|ui| {
                    input_box(ui, &mut app.connect.name_input, "BitChord PC", 64, 190.0);
                    let changed = app.connect.name_input.trim() != snap.device_name;
                    if pill(ui, "Save", None, changed).clicked() {
                        let name = app.connect.name_input.clone();
                        match app.connect.host.set_device_name(&name) {
                            Ok(saved) => {
                                app.connect.name_input = saved;
                                app.toast("Saved PC name");
                            }
                            Err(err) => app.toast(format!("Failed to save PC name: {err}")),
                        }
                    }
                });
            },
        );
    });
}

fn pairing_card(app: &mut App, ui: &mut Ui, snap: &ConnectSnapshot) {
    section_label(ui, "Pair a new Android device", None);
    settings_card(ui, |ui| {
        ui.add_space(12.0);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - 168.0).max(240.0));
                dim(
                    ui,
                    "Open BitChord Android → Settings → Connect (LAN Remote) or Player → Audio Output → BitChord PC, then enter this PIN.",
                );
                ui.add_space(6.0);
                dim(
                    ui,
                    "v1 sends the PIN and playback data unencrypted over this network, so pair on Wi-Fi you trust — or through a VPN like Tailscale, whose tunnel encrypts it.",
                );
                ui.add_space(10.0);
                ui.label(
                    RichText::new("PAIRING PIN (SAVED ACROSS RESTARTS)")
                        .font(theme::semibold(11.0))
                        .color(theme::text_faint()),
                );
                ui.add_space(2.0);
                let spaced_pin = format_pin_display(&snap.pin);
                ui.label(RichText::new(spaced_pin).font(theme::bold(28.0)).color(theme::text()));
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    input_box(ui, &mut app.connect.pin_input, "4–6 digit PIN", 6, 130.0);
                    let dirty = app.connect.pin_input.trim() != snap.pin;
                    if pill(ui, "Save", None, dirty).clicked() {
                        let raw = app.connect.pin_input.clone();
                        match app.connect.host.set_custom_pin(&raw) {
                            Ok(saved) => {
                                app.connect.pin_input = saved;
                                app.connect.pin_feedback = Some(("Saved custom PIN".to_owned(), true));
                            }
                            Err(msg) => {
                                app.connect.pin_feedback = Some((msg, false));
                            }
                        }
                    }
                    if pill(ui, "Random", None, false).clicked() {
                        match app.connect.host.regenerate_pin() {
                            Ok(next) => {
                                app.connect.pin_input = next;
                                app.connect.pin_feedback = Some(("Generated new saved PIN".to_owned(), true));
                            }
                            Err(msg) => {
                                app.connect.pin_feedback = Some((msg, false));
                            }
                        }
                    }
                });

                if let Some((msg, ok)) = &app.connect.pin_feedback {
                    ui.add_space(4.0);
                    let color = if *ok { theme::GREEN } else { theme::RED };
                    ui.label(RichText::new(msg).font(theme::regular(12.0)).color(color));
                }

                ui.add_space(10.0);
                ui.label(
                    RichText::new("Manual address (LAN / Tailscale):")
                        .font(theme::regular(12.5))
                        .color(theme::text_dim()),
                );
                ui.add_space(4.0);
                if snap.addresses.is_empty() {
                    dim(ui, &format!("No LAN IP detected (port {})", snap.port));
                } else {
                    for addr in &snap.addresses {
                        let full = format!("{addr}:{}", snap.port);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&full).font(theme::semibold(13.5)).color(theme::text()));
                            if pill(ui, "Copy", Some(icon::COPY), false).clicked() {
                                ui.ctx().copy_text(full);
                                app.toast("Copied address");
                            }
                        });
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if let Some(link) = snap.pairing_link()
                        && pill(ui, "Copy pairing link", Some(icon::LINK), true).clicked()
                    {
                        ui.ctx().copy_text(link);
                        app.toast("Copied pairing link");
                    }
                    if pill(ui, "Refresh IPs", None, false).clicked() {
                        app.connect.host.refresh_addresses();
                    }
                });
            });

            if let Some(link) = snap.pairing_link() {
                ui.add_space(12.0);
                ui.vertical_centered(|ui| {
                    draw_qr_card(ui, &mut app.connect.qr_cache, &link, 144.0);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Pairing QR")
                            .font(theme::regular(11.5))
                            .color(theme::text_faint()),
                    );
                });
            }
        });
        ui.add_space(12.0);
    });
}

fn paired_devices_card(app: &mut App, ui: &mut Ui, snap: &ConnectSnapshot) {
    let title = format!("Paired devices ({})", snap.paired_clients.len());
    section_label(ui, &title, None);
    settings_card(ui, |ui| {
        if snap.paired_clients.is_empty() {
            ui.add_space(12.0);
            dim(ui, "No paired Android devices yet. Pair once with the PIN above and your phone will reconnect automatically.");
            ui.add_space(12.0);
            return;
        }
        let mut to_revoke: Option<String> = None;
        for (i, client) in snap.paired_clients.iter().enumerate() {
            if i > 0 {
                divider(ui);
            }
            let live = snap.connected_clients.iter().find(|c| c.client_id == client.client_id);
            let subtitle = match live {
                Some(active) => format!("Connected · {}", active.remote_address),
                None => "Paired · offline".to_owned(),
            };
            setting_row(ui, &client.client_name, Some(&subtitle), |ui| {
                ui.horizontal(|ui| {
                    let dot_color = if live.is_some() { theme::GREEN } else { theme::text_faint() };
                    let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.0, dot_color);
                    ui.add_space(6.0);
                    if pill(ui, "Unpair", None, false).clicked() {
                        to_revoke = Some(client.client_id.clone());
                    }
                });
            });
        }
        if let Some(id) = to_revoke {
            match app.connect.host.revoke_client(&id) {
                Ok(()) => app.toast("Unpaired device"),
                Err(err) => app.toast(format!("Disconnected device, but failed to save unpair: {err}")),
            }
        }
    });
}

fn format_pin_display(pin: &str) -> String {
    if pin.len() == 6 {
        format!("{} {}", &pin[..3], &pin[3..])
    } else if pin.is_empty() {
        "—".to_owned()
    } else {
        pin.to_owned()
    }
}

fn dim(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::regular(13.0)).color(theme::text_dim()));
}

fn input_box(ui: &mut Ui, text: &mut String, hint: &str, limit: usize, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 34.0), Sense::hover());
    ui.painter().rect_filled(rect, 9.0, theme::glass(0.08));
    let inner = rect.shrink2(vec2(10.0, 4.0));
    ui.put(
        inner,
        egui::TextEdit::singleline(text)
            .hint_text(RichText::new(hint).color(theme::text_faint()))
            .font(theme::regular(13.5))
            .char_limit(limit)
            .frame(egui::Frame::NONE)
            .align(egui::Align2::LEFT_CENTER)
            .desired_width(inner.width()),
    );
}

fn draw_qr_card(ui: &mut Ui, cache: &mut Option<(String, usize, Vec<bool>)>, data: &str, size: f32) {
    let need_build = cache.as_ref().is_none_or(|(s, _, _)| s != data);
    if need_build {
        if let Ok(code) = qrcode::QrCode::new(data.as_bytes()) {
            let w = code.width();
            let bits: Vec<bool> = code
                .to_colors()
                .into_iter()
                .map(|c| matches!(c, qrcode::Color::Dark))
                .collect();
            *cache = Some((data.to_owned(), w, bits));
        } else {
            *cache = None;
        }
    }

    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(12), Color32::WHITE);

    if let Some((_, modules, bits)) = cache.as_ref()
        && *modules > 0
    {
        let pad = 10.0;
        let inner = rect.shrink(pad);
        let cell = inner.width() / (*modules as f32);
        for row in 0..*modules {
            for col in 0..*modules {
                if bits[row * *modules + col] {
                    let min = pos2(inner.left() + col as f32 * cell, inner.top() + row as f32 * cell);
                    let max = pos2(min.x + cell + 0.35, min.y + cell + 0.35);
                    painter.rect_filled(Rect::from_min_max(min, max), 0.0, Color32::BLACK);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tracks(ids: &[&str]) -> Vec<Track> {
        ids.iter()
            .map(|id| Track { id: (*id).to_owned(), title: (*id).to_owned(), ..Track::default() })
            .collect()
    }

    fn mk_window(tracks: &[Track], start: usize, len: usize, cur: usize, rev: u64) -> PublishedWindow {
        let end = (start + len).min(tracks.len());
        PublishedWindow {
            revision: rev,
            start,
            len: end - start,
            total_len: tracks.len(),
            current_index: Some(cur),
            current_id: tracks.get(cur).map(|t| t.id.clone()),
            window_ids: tracks[start..end].iter().map(|t| t.id.clone()).collect(),
        }
    }

    #[test]
    fn jump_resolves_published_window_indices_and_duplicates() {
        let tracks = mk_tracks(&["a", "b", "c", "b", "d", "b"]);
        // Published window is desktop rows 1..6 (["b", "c", "b", "d", "b"]) containing three "b"s.
        let win = mk_window(&tracks, 1, 5, 2, 1);
        // Selecting the 2nd and 3rd "b" inside the window by relative index resolves to their exact slots.
        assert_eq!(resolve_jump_target(&tracks, Some(&win), "b", Some(2)), Some(3));
        assert_eq!(resolve_jump_target(&tracks, Some(&win), "b", Some(4)), Some(5));
        assert_eq!(resolve_jump_target(&tracks, Some(&win), "", Some(3)), Some(4));
    }

    #[test]
    fn jump_rejects_missing_named_track() {
        let tracks = mk_tracks(&["c", "d"]);
        let win = mk_window(&tracks, 0, 2, 0, 1);
        assert_eq!(resolve_jump_target(&tracks, Some(&win), "b", Some(1)), None);
    }

    #[test]
    fn jump_rejects_index_only_without_window_or_after_reorder_but_keeps_named_lookup() {
        let tracks = mk_tracks(&["x", "y", "z"]);
        assert_eq!(resolve_jump_target(&tracks, None, "", Some(1)), None);
        assert_eq!(resolve_jump_target(&tracks, None, "y", Some(0)), Some(1));

        let win = mk_window(&tracks, 0, 3, 0, 4);
        let reordered = mk_tracks(&["x", "z", "y"]);
        assert_eq!(resolve_jump_target(&reordered, Some(&win), "", Some(1)), None);
        assert_eq!(resolve_jump_target(&reordered, Some(&win), "y", Some(1)), Some(2));
    }

    #[test]
    fn upcoming_edit_requires_matching_revision_even_on_full_queue() {
        let mut tracks = mk_tracks(&["a", "b", "c"]);
        let win = mk_window(&tracks, 0, 3, 0, 5);
        assert!(!apply_upcoming_edit(&mut tracks, 0, Some(&win), None, mk_tracks(&["c"])));
        assert!(!apply_upcoming_edit(&mut tracks, 0, Some(&win), Some(4), mk_tracks(&["c"])));
        assert!(apply_upcoming_edit(&mut tracks, 0, Some(&win), Some(5), mk_tracks(&["c"])));
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "c"]);
    }

    #[test]
    fn upcoming_edit_preserves_unseen_suffix_and_validates_window() {
        let mut tracks = mk_tracks(&["t0", "t1", "t2", "t3", "t4", "t5"]);
        // Advertised window only showed rows 0..4 (["t0", "t1", "t2", "t3"]); t4..t5 are unseen.
        let win = mk_window(&tracks, 0, 4, 0, 7);

        // Unversioned edit on a windowed/truncated queue must be rejected.
        assert!(!apply_upcoming_edit(&mut tracks, 0, Some(&win), None, mk_tracks(&["t1", "t3"])));
        // Mismatched revision must be rejected.
        assert!(!apply_upcoming_edit(&mut tracks, 0, Some(&win), Some(6), mk_tracks(&["t1", "t3"])));

        // Local drag moving unseen "t5" into row 1 while keeping length/current track unchanged must be rejected.
        let mut reordered = tracks.clone();
        let moved = reordered.remove(5);
        reordered.insert(1, moved);
        assert!(!apply_upcoming_edit(&mut reordered, 0, Some(&win), Some(7), mk_tracks(&["t1", "t3"])));

        // Matching revision on unchanged live window splices strictly rows 1..4, preserving t4..t5.
        assert!(apply_upcoming_edit(&mut tracks, 0, Some(&win), Some(7), mk_tracks(&["t1", "t3"])));
        let ids: Vec<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["t0", "t1", "t3", "t4", "t5"]);

        // Applying again with the now-stale window must fail so the host resyncs instead of
        // overwriting the unseen suffix.
        assert!(!apply_upcoming_edit(&mut tracks, 0, Some(&win), Some(7), mk_tracks(&["t1"])));
    }

    #[test]
    fn upcoming_edit_rejects_changed_current_row_even_with_duplicate_id() {
        let mut tracks = mk_tracks(&["a", "a", "b", "c"]);
        let win = mk_window(&tracks, 0, 4, 0, 2);
        // Current row shifted from 0 to 1 (both have ID "a"): must reject instead of inserting duplicate.
        assert!(!apply_upcoming_edit(&mut tracks, 1, Some(&win), Some(2), mk_tracks(&["a", "b"])));
    }
}
