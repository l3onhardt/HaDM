use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use pdm_ipc::{
    StatsResponse, SubscribePayload, SubscribeRequest, TaskProgress, WireWorker, WsEvent,
    WsEventPayload,
};
use tokio::time::{Instant, interval};

use crate::state::{BroadcastEvent, DaemonApp, now_ms};

fn validate_subscription(sub: &SubscribePayload) -> Result<(), &'static str> {
    if sub.rows.len() > 64 {
        return Err("rows exceeds max 64");
    }
    if sub.maps.len() > 16 {
        return Err("maps exceeds max 16");
    }
    if !matches!(sub.hz, 1 | 2 | 5 | 10 | 20) {
        return Err("hz must be one of 1, 2, 5, 10, 20");
    }
    let row_set: HashSet<&str> = sub.rows.iter().map(|s| s.as_str()).collect();
    if row_set.len() != sub.rows.len() {
        return Err("duplicate task id in rows");
    }
    let map_set: HashSet<&str> = sub.maps.iter().map(|s| s.as_str()).collect();
    if map_set.len() != sub.maps.len() {
        return Err("duplicate task id in maps");
    }
    for m in &sub.maps {
        let in_rows = row_set.contains(m.as_str());
        let is_inspect = sub.inspect.as_deref() == Some(m.as_str());
        if !in_rows && !is_inspect {
            return Err("maps must be subset of rows or equal to inspect");
        }
    }
    Ok(())
}

pub async fn handle_events_ws(socket: WebSocket, app: Arc<DaemonApp>) {
    let (mut sender, mut receiver) = socket.split();

    // Client must send initial subscribe within 5 seconds (tolerating Ping/Pong frames).
    let init_deadline = Instant::now() + Duration::from_secs(5);
    let first_sub = loop {
        let remaining = init_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = send_control(
                &mut sender,
                Message::Close(Some(CloseFrame {
                    code: 4002,
                    reason: "subscribe timeout".into(),
                })),
            )
            .await;
            return;
        }
        match tokio::time::timeout(remaining, receiver.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                match serde_json::from_str::<SubscribeRequest>(&txt) {
                    Ok(req)
                        if req.v == 1
                            && req.sub >= 1
                            && validate_subscription(&req.payload).is_ok() =>
                    {
                        break req;
                    }
                    _ => {
                        let _ = send_control(
                            &mut sender,
                            Message::Close(Some(CloseFrame {
                                code: 4002,
                                reason: "invalid subscribe".into(),
                            })),
                        )
                        .await;
                        return;
                    }
                }
            }
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = send_control(&mut sender, Message::Pong(p)).await;
            }
            Ok(Some(Ok(Message::Pong(_)))) => continue,
            _ => {
                let _ = send_control(
                    &mut sender,
                    Message::Close(Some(CloseFrame {
                        code: 4002,
                        reason: "subscribe timeout".into(),
                    })),
                )
                .await;
                return;
            }
        }
    };

    let mut frame_n: u64 = 0;
    let mut current_sub_gen = first_sub.sub;
    let mut current_sub = first_sub.payload;

    // Subscribe to broadcast BEFORE capturing snapshot barrier so zero events are lost.
    let mut rx = app.subscribe_events();
    let mut shutdown_rx = app.subscribe_shutdown();

    let Ok(mut barrier_seq) =
        send_snapshot_and_maps(&mut sender, &app, &current_sub, current_sub_gen, &mut frame_n)
            .await
    else {
        return;
    };

    // Latest-wins telemetry coalescing buffers
    let mut pending_progress: HashMap<String, TaskProgress> = HashMap::new();
    let mut pending_maps: HashMap<String, (u64, String)> = HashMap::new();
    let mut pending_inspect: Option<(TaskProgress, Vec<WireWorker>)> = None;
    let mut pending_stats: Option<StatsResponse> = None;

    let mut tick_period = Duration::from_millis((1000 / u64::from(current_sub.hz.max(1))).max(50));
    let mut telemetry_tick = interval(tick_period);
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ping_tick = tokio::time::interval_at(
        Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_map_flush = Instant::now();
    let mut pong_deadline: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                let _ = send_control(&mut sender, Message::Close(Some(CloseFrame {
                    code: 1001,
                    reason: "daemon stopping".into(),
                }))).await;
                break;
            }
            _ = async {
                match pong_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            } => {
                tracing::debug!("WS client missed 10s pong deadline; closing");
                let _ = send_control(&mut sender, Message::Close(Some(CloseFrame {
                    code: 1001,
                    reason: "pong timeout".into(),
                }))).await;
                break;
            }
            _ = ping_tick.tick() => {
                if send_control(&mut sender, Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                if pong_deadline.is_none() {
                    pong_deadline = Some(Instant::now() + Duration::from_secs(10));
                }
            }
            _ = telemetry_tick.tick() => {
                if !pending_progress.is_empty() {
                    let items: Vec<TaskProgress> = pending_progress.drain().map(|(_, v)| v).collect();
                    frame_n += 1;
                    let ev = WsEvent {
                        v: 1,
                        sub: current_sub_gen,
                        n: frame_n,
                        seq: None,
                        catalog_rev: None,
                        body: WsEventPayload::TaskProgressBatch { at_ms: now_ms(), items },
                    };
                    if send_event(&mut sender, &ev).await.is_err() {
                        break;
                    }
                }
                if let Some((progress, workers)) = pending_inspect.take() {
                    frame_n += 1;
                    let ev = WsEvent {
                        v: 1,
                        sub: current_sub_gen,
                        n: frame_n,
                        seq: None,
                        catalog_rev: None,
                        body: WsEventPayload::TaskInspectorTick {
                            at_ms: now_ms(),
                            progress,
                            workers,
                        },
                    };
                    if send_event(&mut sender, &ev).await.is_err() {
                        break;
                    }
                }
                if !pending_maps.is_empty() && last_map_flush.elapsed() >= Duration::from_millis(100) {
                    last_map_flush = Instant::now();
                    for (id, (rev, map)) in pending_maps.drain() {
                        frame_n += 1;
                        let ev = WsEvent {
                            v: 1,
                            sub: current_sub_gen,
                            n: frame_n,
                            seq: None,
                            catalog_rev: None,
                            body: WsEventPayload::TaskSegmentMap { id, rev, map },
                        };
                        if send_event(&mut sender, &ev).await.is_err() {
                            return;
                        }
                    }
                }
                if let Some(stats) = pending_stats.take() {
                    frame_n += 1;
                    let ev = WsEvent {
                        v: 1,
                        sub: current_sub_gen,
                        n: frame_n,
                        seq: None,
                        catalog_rev: None,
                        body: WsEventPayload::GlobalStats(stats),
                    };
                    if send_event(&mut sender, &ev).await.is_err() {
                        break;
                    }
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(BroadcastEvent::Durable { seq, catalog_rev, payload }) => {
                        if seq <= barrier_seq || !current_sub.lifecycle {
                            continue;
                        }
                        frame_n += 1;
                        let out = WsEvent {
                            v: 1,
                            sub: current_sub_gen,
                            n: frame_n,
                            seq: Some(seq),
                            catalog_rev: Some(catalog_rev),
                            body: payload,
                        };
                        if send_event(&mut sender, &out).await.is_err() {
                            break;
                        }
                    }
                    Ok(BroadcastEvent::Progress { task_id, progress, workers, segment_map }) => {
                        if current_sub.rows.iter().any(|r| r == &task_id) {
                            pending_progress.insert(task_id.clone(), progress.clone());
                        }
                        if current_sub.maps.iter().any(|m| m == &task_id)
                            && let Some(map) = segment_map
                        {
                            pending_maps.insert(task_id.clone(), (progress.rev, map));
                        }
                        if current_sub.inspect.as_deref() == Some(task_id.as_str()) {
                            pending_inspect = Some((progress, workers));
                        }
                    }
                    Ok(BroadcastEvent::Stats(stats)) => {
                        if current_sub.global {
                            pending_stats = Some(stats);
                        }
                    }
                    Ok(BroadcastEvent::Extension(ext)) => {
                        if current_sub.global {
                            frame_n += 1;
                            let out = WsEvent {
                                v: 1,
                                sub: current_sub_gen,
                                n: frame_n,
                                seq: None,
                                catalog_rev: None,
                                body: WsEventPayload::ExtensionStatus(ext),
                            };
                            if send_event(&mut sender, &out).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(BroadcastEvent::Media(_,body)) => {
                        frame_n+=1;
                        let ev=WsEvent{v:1,sub:current_sub_gen,n:frame_n,seq:None,catalog_rev:None,body};
                        if send_event(&mut sender,&ev).await.is_err(){break;}
                    }
                    Ok(BroadcastEvent::RulesSync(_) | BroadcastEvent::BrowserRetry{..} | BroadcastEvent::BrowserStarted(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Resync cleanly via 4003
                        let _ = sender.send(Message::Close(Some(CloseFrame {
                            code: 4003,
                            reason: "resync required".into(),
                        }))).await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        match serde_json::from_str::<SubscribeRequest>(&txt) {
                            Ok(req) if req.v == 1 && req.sub > current_sub_gen && validate_subscription(&req.payload).is_ok() => {
                                current_sub_gen = req.sub;
                                if current_sub == req.payload { continue; }
                                current_sub = req.payload;
                                pending_progress.clear();
                                pending_maps.clear();
                                pending_inspect = None;
                                pending_stats = None;
                                tick_period = Duration::from_millis((1000 / u64::from(current_sub.hz.max(1))).max(50));
                                telemetry_tick = interval(tick_period);
                                telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                                let Ok(next_barrier) = send_snapshot_and_maps(
                                    &mut sender,
                                    &app,
                                    &current_sub,
                                    current_sub_gen,
                                    &mut frame_n,
                                )
                                .await
                                else {
                                    break;
                                };
                                barrier_seq = next_barrier;
                            }
                            _ => {
                                let _ = send_control(&mut sender, Message::Close(Some(CloseFrame {
                                    code: 4002,
                                    reason: "invalid subscribe update".into(),
                                }))).await;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        pong_deadline = None;
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if send_control(&mut sender, Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn send_snapshot_and_maps(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    app: &DaemonApp,
    sub: &SubscribePayload,
    sub_gen: u32,
    frame_n: &mut u64,
) -> Result<u64, ()> {
    let snap = app.build_snapshot(sub);
    let barrier_seq = snap.seq;
    *frame_n += 1;
    let snap_ev = WsEvent {
        v: 1,
        sub: sub_gen,
        n: *frame_n,
        seq: None,
        catalog_rev: None,
        body: WsEventPayload::Snapshot(snap),
    };
    send_event(sender, &snap_ev).await?;

    for map_id in &sub.maps {
        if let Some((rev, map)) = app.get_segment_map(map_id) {
            *frame_n += 1;
            let ev = WsEvent {
                v: 1,
                sub: sub_gen,
                n: *frame_n,
                seq: None,
                catalog_rev: None,
                body: WsEventPayload::TaskSegmentMap {
                    id: map_id.clone(),
                    rev,
                    map,
                },
            };
            send_event(sender, &ev).await?;
        }
    }
    Ok(barrier_seq)
}

async fn send_control(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: Message,
) -> Result<(), ()> {
    tokio::time::timeout(Duration::from_secs(5), sender.send(msg))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn send_event(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    ev: &WsEvent,
) -> Result<(), ()> {
    let text = serde_json::to_string(ev).map_err(|_| ())?;
    tokio::time::timeout(Duration::from_secs(5), sender.send(Message::Text(text.into())))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}
