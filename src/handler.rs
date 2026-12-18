use crate::{
    http::EspConnectInfo,
    log_packet::LogPacket,
    structs::{SharedAppState, TimerPacket, TimerPacketInner},
};
use anyhow::Result;
use axum::extract::ws::{Message, WebSocket};
use tracing::{error, info, trace};

pub async fn handle_client(
    mut socket: WebSocket,
    esp_connect_info: &EspConnectInfo,
    state: SharedAppState,
) -> Result<()> {
    tracing::info!(
        file = format!("device_{:X}", esp_connect_info.id),
        "============= Client connected! ============="
    );

    // never hold a state guard across an update: it parks ServerStatus' write, and every new
    // connection behind it, until the update ends
    let updates_allowed = state.inner.read().await.should_update;
    if updates_allowed
        && let Some(firmware) = super::updater::should_update(&state, esp_connect_info).await?
    {
        tracing::info!(
            file = format!("device_{:X}", esp_connect_info.id),
            "Starting update."
        );
        super::updater::update_client(&mut socket, esp_connect_info, firmware).await?;

        return Ok(());
    }

    send_epoch_time(&mut socket).await?;
    send_device_status(&mut socket, esp_connect_info, &state).await?;
    _ = crate::socket::api::send_device_connected(esp_connect_info.id, &esp_connect_info.version)
        .await;
    let mut bc = state.get_bc().await;
    // requests wait for the backend (up to UNIX_TIMEOUT) in their own tasks, so this loop keeps
    // reading frames, and with that answering the device's pings; their replies come back here
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel::<TimerPacket>();

    let interval_time = std::time::Duration::from_secs(5);
    let mut hb_interval = tokio::time::interval(interval_time);
    // an update or a slow send delays ticks; firing them in a burst would judge the heartbeat
    // before the device could answer the ping and drop the connection
    hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hb_received = true;

    loop {
        tokio::select! {
            _ = hb_interval.tick() => {
                if !hb_received {
                    error!("Closing connection due to no heartbeat ({:X})", esp_connect_info.id);
                    tracing::error!(file = format!("device_{:X}", esp_connect_info.id), "============= Closing connection (due to no heartbeat) =============");
                    break;
                }

                let msg = Message::Ping(vec![].into());
                socket.send(msg).await?;
                hb_received = false;
            }
            Ok(res) = bc.recv() => {
                match res {
                    crate::structs::BroadcastPacket::Build => {
                        let updates_allowed = state.inner.read().await.should_update;
                        if !updates_allowed {
                            continue;
                        }

                        let firmware = super::updater::should_update(&state, esp_connect_info).await?;
                        if let Some(firmware) = firmware {
                            let res = super::updater::update_client(&mut socket, esp_connect_info, firmware).await?;
                            if res {
                                break;
                            }
                        }
                    },
                    crate::structs::BroadcastPacket::Resp((esp_id, packet)) => {
                        if esp_connect_info.id == esp_id {
                            let resp = serde_json::to_string(&packet)?;
                            socket.send(Message::Text(resp.into())).await?;
                        }
                    },
                    crate::structs::BroadcastPacket::UpdateDeviceSettings => {
                        send_device_status(&mut socket, esp_connect_info, &state).await?;
                    }
                    crate::structs::BroadcastPacket::ForceUpdate((hw, firmware)) => {
                        if firmware.firmware == esp_connect_info.firmware && hw == esp_connect_info.hw {
                            let res = super::updater::update_client(&mut socket, esp_connect_info, firmware).await?;
                            if res {
                                break;
                            }
                        }
                    }
                }
            }
            Some(reply) = reply_rx.recv() => {
                let reply = serde_json::to_string(&reply)?;
                socket.send(Message::Text(reply.into())).await?;
            }
            msg = socket.recv() => {
                let msg = msg.ok_or_else(|| anyhow::anyhow!("Frame option is null"))??;
                let res = on_ws_msg(msg, esp_connect_info, &mut hb_received, &state, &reply_tx).await;

                match res {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(e) => {
                        error!("Ws read frame error: {}", e);
                    }
                }
            }
        }
    }

    Ok(())
}

async fn send_device_status(
    socket: &mut WebSocket,
    esp_connect_info: &EspConnectInfo,
    state: &SharedAppState,
) -> Result<()> {
    let state = state.inner.read().await;
    let settings = state.devices_settings.get(&esp_connect_info.id);
    let settings_frame = if let Some(settings) = settings {
        TimerPacket {
            tag: None,
            data: TimerPacketInner::DeviceSettings {
                added: true,
                locales: state.locales.clone(),
                default_locale: state.default_locale.clone(),
                fkm_token: state.fkm_token,
                secure_rfid: state.secure_rfid,
                auto_setup: state.auto_setup,
                sound_enabled: state.station_sound_enabled(Some(settings)),
                volume: state.buzzer_volume,
            },
        }
    } else {
        TimerPacket {
            tag: None,
            data: TimerPacketInner::DeviceSettings {
                added: false,
                locales: state.locales.clone(),
                default_locale: state.default_locale.clone(),
                fkm_token: 0,
                secure_rfid: false,
                auto_setup: false,
                sound_enabled: state.sound_enabled,
                volume: state.buzzer_volume,
            },
        }
    };

    drop(state);
    let response = serde_json::to_string(&settings_frame)?;
    socket.send(Message::Text(response.into())).await?;
    Ok(())
}

async fn send_epoch_time(socket: &mut WebSocket) -> Result<()> {
    let packet = TimerPacket {
        tag: None,
        data: TimerPacketInner::EpochTime {
            current_epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        },
    };

    let resp = serde_json::to_string(&packet)?;
    socket.send(Message::Text(resp.into())).await?;
    Ok(())
}

async fn on_ws_msg(
    msg: Message,
    esp_connect_info: &EspConnectInfo,
    hb_received: &mut bool,
    state: &SharedAppState,
    reply_tx: &tokio::sync::mpsc::UnboundedSender<TimerPacket>,
) -> Result<bool> {
    match msg {
        Message::Close(frame) => {
            if let Some(frame) = frame {
                info!(
                    "Closing connection ({}) Reason: {} ({:X})",
                    frame.code,
                    frame.reason.to_string(),
                    esp_connect_info.id
                );
                info!(
                    file = format!("device_{:X}", esp_connect_info.id),
                    "Closing connection ({}) Reason: {}",
                    frame.code,
                    frame.reason.to_string()
                );
            } else {
                info!("Closing connection");
            }
            return Ok(true);
        }
        Message::Pong(_) => {
            *hb_received = true;
        }
        Message::Text(payload) => {
            tracing::trace!("WS payload recv [{:X}]: {payload}", esp_connect_info.id);

            let response: TimerPacket = serde_json::from_str(&payload)?;
            let (esp_connect_info, state) = (esp_connect_info.clone(), state.clone());
            let reply_tx = reply_tx.clone();
            tokio::spawn(async move {
                match on_timer_response(response, &esp_connect_info, &state).await {
                    // the connection may be gone by now; its reply then has nowhere to go
                    Ok(Some(reply)) => _ = reply_tx.send(reply),
                    Ok(None) => {}
                    Err(e) => error!("on_timer_response error: {e:?}"),
                }
            });

            *hb_received = true;
        }
        Message::Binary(buf) => {
            let esp_id = esp_connect_info.id;
            if buf.first() == Some(&b'L') {
                match crate::log_packet::parse_log_packet(&buf) {
                    Ok(packet) => on_log_packet(packet, esp_id, state).await,
                    Err(e) => {
                        tracing::error!(
                            file = format!("device_{esp_id:X}"),
                            "Logs read error: {e}"
                        );
                    }
                }
            } else if buf.len() > 1 && buf[0] == b'C' {
                let error_log_buf = &buf[1..];
                if let Ok(parsed) = crate::error_log::parse_error_log_entries(error_log_buf) {
                    tracing::info!(
                        file = format!("device_{esp_id:X}"),
                        "DUMPED CRASH LOG: {parsed:#?}"
                    );
                } else {
                    tracing::info!(
                        file = format!("device_{esp_id:X}"),
                        "CRASH LOG INVALID FORMAT!"
                    );
                }
            }

            *hb_received = true;
        }

        _ => {}
    }

    Ok(false)
}

async fn on_log_packet(packet: LogPacket<'_>, esp_id: u32, state: &SharedAppState) {
    if packet.truncated {
        tracing::warn!(file = format!("device_{esp_id:X}"), "LOGS TRUNCATED!");
    }

    for line in &packet.lines {
        const RESET: &str = "\u{001B}[0m";
        let color = match line.as_bytes().first() {
            Some(b'E') => "\u{001B}[31m",
            Some(b'W') => "\u{001B}[33m",
            Some(b'I') => "\u{001B}[32m",
            Some(b'D') => "\u{001B}[34m",
            Some(b'T') => "\u{001B}[35m",
            _ => "",
        };

        tracing::info!(file = format!("device_{esp_id:X}"), "{color}{line}{RESET}");
    }

    if packet.lines_malformed {
        tracing::error!(file = format!("device_{esp_id:X}"), "Logs read error!");
    }

    let inner_state = state.inner.read().await;
    if inner_state.devices_settings.contains_key(&esp_id) {
        drop(inner_state);
        _ = crate::socket::api::send_current_state(esp_id, packet).await;
    }
}

/// Handles a packet from the device; returns the reply to send back, if it gets one.
async fn on_timer_response(
    response: TimerPacket,
    esp_connect_info: &EspConnectInfo,
    state: &SharedAppState,
) -> Result<Option<TimerPacket>> {
    let esp_id = esp_connect_info.id;

    match response.data {
        TimerPacketInner::CardInfoRequest {
            card_id,
            is_competitor,
            attendance_device,
            sign_key,
            phone,
        } => {
            let Some(device_settings) = state
                .inner
                .read()
                .await
                .devices_settings
                .get(&esp_id)
                .cloned()
            else {
                return Err(anyhow::anyhow!("Device not added"));
            };

            if let Some(dev_sign_key) = device_settings.sign_key
                && dev_sign_key != sign_key
            {
                return Err(anyhow::anyhow!("Wrong sign key!"));
            }

            let phone = match phone {
                None => None,
                Some(proof) => match proof.to_unix() {
                    Some(proof) => Some(proof),
                    None => {
                        tracing::warn!(
                            file = format!("device_{esp_id:X}"),
                            card_id,
                            public_key_len = proof.public_key.len(),
                            nonce_len = proof.nonce.len(),
                            signature_len = proof.signature.len(),
                            "Phone proof with wrong field lengths, tap rejected"
                        );
                        return Ok(Some(TimerPacket {
                            tag: response.tag,
                            data: TimerPacketInner::ApiError {
                                error: "Phone tap failed, try again".to_string(),
                                should_reset_time: false,
                            },
                        }));
                    }
                },
            };

            let attendance_device = attendance_device.unwrap_or(false);
            if attendance_device {
                let data = match crate::socket::api::mark_attendance(esp_id, card_id, phone).await {
                    Ok(()) => TimerPacketInner::AttendanceMarked,
                    Err(e) => TimerPacketInner::ApiError {
                        error: e.message,
                        should_reset_time: e.should_reset_time,
                    },
                };
                return Ok(Some(TimerPacket {
                    tag: response.tag,
                    data,
                }));
            }

            let response = match crate::socket::api::get_competitor_info(
                card_id,
                esp_connect_info.id,
                is_competitor,
                phone,
            )
            .await
            {
                Ok(info) => {
                    let registrant_display = match info.registrant_id {
                        Some(x) => format!(" ({x})"),
                        None => String::new(),
                    };

                    trace!("Card info: {} {:X} {:?}", card_id, esp_id, info);

                    TimerPacket {
                        tag: response.tag,
                        data: TimerPacketInner::CardInfoResponse {
                            card_id,
                            country_iso2: info.country_iso2.unwrap_or_default(),
                            display: format!("{}{}", info.name, registrant_display),
                            can_compete: info.can_compete,
                            possible_groups: info.possible_groups,
                        },
                    }
                }
                Err(e) => TimerPacket {
                    tag: response.tag,
                    data: TimerPacketInner::ApiError {
                        error: e.message,
                        should_reset_time: e.should_reset_time,
                    },
                },
            };

            return Ok(Some(response));
        }
        TimerPacketInner::AssignCardRequest {
            card_id,
            signed,
            sign_key,
        } => {
            let Some(device_settings) = state
                .inner
                .read()
                .await
                .devices_settings
                .get(&esp_id)
                .cloned()
            else {
                return Err(anyhow::anyhow!("Device not added"));
            };

            if let Some(dev_sign_key) = device_settings.sign_key
                && dev_sign_key != sign_key
            {
                return Err(anyhow::anyhow!("Wrong sign key!"));
            }

            trace!("Assign card: {card_id} {esp_id:X} signed: {signed}");
            let data = match crate::socket::api::assign_card(esp_id, card_id, signed).await {
                // the station's LCD only shows ASCII, and line2 carries the person's name
                Ok((line1, line2)) => TimerPacketInner::AssignCardResponse {
                    line1: unidecode::unidecode(&line1),
                    line2: unidecode::unidecode(&line2),
                },
                // there is no attempt to reset in card mode
                Err(e) => TimerPacketInner::ApiError {
                    error: e.message,
                    should_reset_time: false,
                },
            };

            return Ok(Some(TimerPacket {
                tag: response.tag,
                data,
            }));
        }
        TimerPacketInner::Solve {
            solve_time,
            penalty,
            competitor_id,
            judge_id,
            timestamp,
            session_id,
            delegate,
            inspection_time,
            group_id,
            sign_key,
        } => {
            let Some(device_settings) = state
                .inner
                .read()
                .await
                .devices_settings
                .get(&esp_id)
                .cloned()
            else {
                return Err(anyhow::anyhow!("Device not added"));
            };

            if let Some(dev_sign_key) = device_settings.sign_key
                && dev_sign_key != sign_key
            {
                return Err(anyhow::anyhow!("Wrong sign key!"));
            }

            trace!(
                "Solve: {solve_time} ({penalty}) {competitor_id} {esp_id:X} {timestamp} {session_id} {delegate} {group_id}"
            );
            let res = crate::socket::api::send_solve_entry(
                solve_time,
                penalty,
                timestamp,
                esp_id,
                judge_id,
                competitor_id,
                delegate,
                &session_id,
                inspection_time,
                &group_id,
            )
            .await;

            let resp = match res {
                Ok(unix_utils::response::UnixResponseData::EnterAttemptResp { message }) => {
                    if delegate {
                        return Ok(None);
                    }

                    TimerPacket {
                        tag: response.tag,
                        data: TimerPacketInner::SolveConfirm {
                            session_id,
                            competitor_id,
                            message,
                        },
                    }
                }
                Ok(_) => {
                    if delegate {
                        return Ok(None);
                    }

                    TimerPacket {
                        tag: response.tag,
                        data: TimerPacketInner::SolveConfirm {
                            session_id,
                            competitor_id,
                            message: "None".to_string(),
                        },
                    }
                }
                Err(e) => TimerPacket {
                    tag: response.tag,
                    data: TimerPacketInner::ApiError {
                        error: e.message,
                        should_reset_time: e.should_reset_time,
                    },
                },
            };

            return Ok(Some(resp));
        }
        TimerPacketInner::Battery { level, voltage: _ } => {
            let inner_state = state.inner.read().await;
            if inner_state.devices_settings.contains_key(&esp_id) {
                drop(inner_state);
                _ = crate::socket::api::send_battery_status(esp_id, level).await;
            }
        }
        TimerPacketInner::Add { firmware, sign_key } => {
            let inner_state = state.inner.read().await;
            if should_forward_add(inner_state.devices_settings.get(&esp_id), sign_key) {
                drop(inner_state);
                _ = crate::socket::api::add_device(
                    esp_id,
                    sign_key,
                    &esp_connect_info.hw,
                    &firmware,
                )
                .await;
                trace!("Add device: {:X}", esp_id);
            }
        }
        TimerPacketInner::TestAck(snapshot) => {
            let inner_state = state.inner.read().await;
            if inner_state.devices_settings.contains_key(&esp_id) {
                drop(inner_state);
                _ = crate::socket::api::send_test_ack(esp_id, snapshot).await;
            }
        }
        _ => {
            trace!("Not implemented timer response received: {:?}", response);
        }
    }

    Ok(None)
}

/// A device asks to be added when it's unknown, or when it comes back with a new sign key (its
/// own was reset): the backend then asks in the panel whether to accept the new key. An `Add`
/// with the key it already has is a repeat and isn't forwarded.
fn should_forward_add(known: Option<&crate::structs::DeviceSettings>, sign_key: u32) -> bool {
    known.is_none_or(|device| device.sign_key != Some(sign_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structs::DeviceSettings;
    use futures_util::{SinkExt, StreamExt};
    use std::{sync::Once, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream, UnixListener, UnixStream},
        time::timeout,
    };
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite};
    use unix_utils::request::UnixRequestData;

    const DEVICE_ID: u32 = 1;
    const TIMEOUT: Duration = Duration::from_secs(2);

    type Device = WebSocketStream<MaybeTlsStream<TcpStream>>;

    fn provide_newer_firmware() {
        static SETUP: Once = Once::new();
        SETUP.call_once(|| {
            let dir = std::env::temp_dir().join(format!("fkm-fw-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            // the tail isn't utf8, so the version is taken from the file name
            std::fs::write(dir.join("v4_STATION_v3.5.0.bin"), [0xFF; 8192]).unwrap();
            // SAFETY: nothing else in the tests touches the environment
            unsafe { std::env::set_var("FIRMWARE_DIR", dir) };
        });
    }

    async fn state_with_device(should_update: bool) -> SharedAppState {
        let state = SharedAppState::new(false).await;
        let mut inner = state.inner.write().await;
        inner.server_status_received = true;
        inner.should_update = should_update;
        inner
            .devices_settings
            .insert(DEVICE_ID, DeviceSettings::default());
        drop(inner);
        state
    }

    async fn connect_device(state: &SharedAppState) -> Device {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::http::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await });

        let url = format!("ws://{addr}/?id={DEVICE_ID}&ver=v3.4.4&hw=v4&firmware=STATION");
        connect_async(url).await.unwrap().0
    }

    async fn wait_for_frame(device: &mut Device, wanted: fn(&tungstenite::Message) -> bool) {
        let search = async {
            while let Some(frame) = device.next().await {
                if wanted(&frame.unwrap()) {
                    return;
                }
            }
            panic!("connection closed");
        };
        timeout(TIMEOUT, search).await.expect("frame not received");
    }

    async fn wait_for_tracking(state: &SharedAppState, connected: bool, within: Duration) {
        let settled = async {
            while state.connected_devices.contains(DEVICE_ID) != connected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(within, settled)
            .await
            .expect("tracking not updated");
    }

    fn is_start_update(frame: &tungstenite::Message) -> bool {
        frame.to_text().is_ok_and(|t| t.contains("start_update"))
    }

    // the first heartbeat goes out after the broadcast subscription
    async fn wait_until_listening(device: &mut Device) {
        wait_for_frame(device, tungstenite::Message::is_ping).await;
    }

    /// tokio's RwLock is fair: one reader that holds its guard for long is enough to park a
    /// writer, and with it every reader that comes after.
    async fn assert_readers_pass_a_writer(state: &SharedAppState) {
        let writer_state = state.clone();
        let writer = tokio::spawn(async move { drop(writer_state.inner.write().await) });
        tokio::task::yield_now().await;

        let reader = timeout(TIMEOUT, state.inner.read()).await;
        drop(reader.expect("reader blocked behind a writer"));
        timeout(TIMEOUT, writer)
            .await
            .expect("writer blocked")
            .unwrap();
    }

    async fn attach_backend(state: &SharedAppState) -> UnixStream {
        let path = std::env::temp_dir().join(format!("fkm-unix-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let listener = UnixListener::bind(path).unwrap();
        crate::UNIX_SOCKET.init(path, state.clone()).await.unwrap();
        let (backend, _) = timeout(TIMEOUT, listener.accept()).await.unwrap().unwrap();
        std::fs::remove_file(path).unwrap();
        backend
    }

    // every connection announces itself, the other tests' ones included
    async fn read_request(backend: &mut UnixStream) -> String {
        loop {
            let request = read_any_request(backend).await;
            if !request.contains("DeviceConnected") {
                return request;
            }
        }
    }

    async fn read_any_request(backend: &mut UnixStream) -> String {
        let read = async {
            let mut frame = Vec::new();
            loop {
                match backend.read_u8().await.unwrap() {
                    0 => return String::from_utf8(frame).unwrap(),
                    byte => frame.push(byte),
                }
            }
        };
        timeout(TIMEOUT, read).await.expect("no backend request")
    }

    #[test]
    fn add_is_forwarded_for_an_unknown_device_or_a_new_key() {
        let known = DeviceSettings {
            sign_key: Some(1234),
            ..Default::default()
        };

        assert!(should_forward_add(None, 1234));
        assert!(should_forward_add(Some(&known), 5678));
        assert!(should_forward_add(Some(&DeviceSettings::default()), 5678));
        assert!(!should_forward_add(Some(&known), 1234));
    }

    #[tokio::test]
    async fn a_muted_station_gets_its_sound_and_the_volume_on_connect() {
        let state = state_with_device(false).await;
        {
            let mut inner = state.inner.write().await;
            inner.buzzer_volume = Some(7);
            inner.devices_settings.insert(
                DEVICE_ID,
                DeviceSettings {
                    sign_key: None,
                    sound_enabled: Some(false),
                },
            );
        }

        let mut device = connect_device(&state).await;
        wait_for_frame(&mut device, |frame| {
            let Ok(text) = frame.to_text() else {
                return false;
            };
            let Ok(packet) = serde_json::from_str::<serde_json::Value>(text) else {
                return false;
            };
            let settings = &packet["data"]["device_settings"];
            settings["sound_enabled"] == false && settings["volume"] == 7
        })
        .await;
    }

    #[tokio::test]
    async fn update_on_connect_leaves_the_state_lock_free() {
        provide_newer_firmware();
        let state = state_with_device(true).await;

        let mut device = connect_device(&state).await;
        wait_for_frame(&mut device, is_start_update).await;

        assert_readers_pass_a_writer(&state).await;
    }

    #[tokio::test]
    async fn update_from_build_broadcast_leaves_the_state_lock_free() {
        provide_newer_firmware();
        let state = state_with_device(false).await;
        let mut device = connect_device(&state).await;
        wait_until_listening(&mut device).await;

        state.inner.write().await.should_update = true;
        state.build_broadcast().await;
        wait_for_frame(&mut device, is_start_update).await;

        assert_readers_pass_a_writer(&state).await;
    }

    #[tokio::test]
    async fn clean_close_clears_the_device() {
        let state = state_with_device(false).await;
        let mut device = connect_device(&state).await;
        wait_for_tracking(&state, true, TIMEOUT).await;

        device.close(None).await.unwrap();
        wait_for_tracking(&state, false, TIMEOUT).await;
    }

    #[tokio::test]
    async fn broken_connection_clears_the_device() {
        let state = state_with_device(false).await;
        let device = connect_device(&state).await;
        wait_for_tracking(&state, true, TIMEOUT).await;

        // no close frame: the read fails and handle_client returns an error
        drop(device);
        wait_for_tracking(&state, false, TIMEOUT).await;
    }

    // a device that resets drops off without a word, and has to become configurable again
    #[tokio::test]
    async fn missed_heartbeat_clears_the_device() {
        let state = state_with_device(false).await;
        let _silent_device = connect_device(&state).await;
        wait_for_tracking(&state, true, TIMEOUT).await;

        wait_for_tracking(&state, false, Duration::from_secs(8)).await;
    }

    #[tokio::test]
    async fn overlapping_connections_keep_the_device_tracked() {
        let state = state_with_device(false).await;
        let mut old_device = connect_device(&state).await;
        wait_until_listening(&mut old_device).await;
        let mut new_device = connect_device(&state).await;
        wait_until_listening(&mut new_device).await;

        drop(old_device);
        // the old connection's task has to be gone, or this passes on its count alone
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(state.connected_devices.contains(DEVICE_ID));

        drop(new_device);
        wait_for_tracking(&state, false, TIMEOUT).await;
    }

    // one test because UNIX_SOCKET can only be initialised once
    #[tokio::test]
    async fn backend_traffic_does_not_wait_on_the_locks() {
        let state = state_with_device(false).await;
        let mut backend = attach_backend(&state).await;
        let mut device = connect_device(&state).await;
        wait_until_listening(&mut device).await;

        let connected = read_any_request(&mut backend).await;
        assert!(connected.contains(r#""type":"DeviceConnected""#));
        assert!(connected.contains(r#""firmwareVersion":"v3.4.4""#));

        // tagged requests: the replies would have to come through the socket loop
        let battery = r#"{"data":{"battery":{"level":50.0}}}"#;
        device
            .send(tungstenite::Message::text(battery))
            .await
            .unwrap();
        assert!(read_request(&mut backend).await.contains("Battery"));
        assert_readers_pass_a_writer(&state).await;

        let log_state = state.clone();
        tokio::spawn(async move {
            let packet = LogPacket {
                timer_running: Some(true),
                ..Default::default()
            };
            on_log_packet(packet, DEVICE_ID, &log_state).await;
        });
        let current = read_request(&mut backend).await;
        assert!(current.contains(r#""type":"CurrentTimeInfo""#));
        assert!(current.contains(r#""timerRunning":true"#));
        assert!(current.contains(r#""inspectionRunning":null"#));
        assert_readers_pass_a_writer(&state).await;

        // a request waiting on a slow backend must not hold up the pong: the device takes a
        // silent link for a dead one, drops it and sends again
        let solve = serde_json::json!({"tag": 7, "data": {"solve": {
            "solve_time": 12340, "penalty": 0, "competitor_id": 11, "judge_id": 22,
            "timestamp": 1_700_000_000, "session_id": "s-1", "delegate": false,
            "inspection_time": 0, "group_id": "333-r1-g1", "sign_key": 0,
        }}});
        device
            .send(tungstenite::Message::text(solve.to_string()))
            .await
            .unwrap();
        let attempt = read_request(&mut backend).await;
        assert!(attempt.contains(r#""type":"EnterAttempt""#));

        device
            .send(tungstenite::Message::Ping(vec![].into()))
            .await
            .unwrap();
        wait_for_frame(&mut device, tungstenite::Message::is_pong).await;

        let tag = serde_json::from_str::<serde_json::Value>(&attempt).unwrap()["tag"].clone();
        let reply = serde_json::json!({"tag": tag, "type": "EnterAttemptResp",
            "data": {"message": "Attempt entered"}});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            frame
                .to_text()
                .is_ok_and(|t| t.contains(r#""tag":7"#) && t.contains("Attempt entered"))
        })
        .await;

        // a card tapped in card mode goes to the backend and its answer back with the same tag
        let assign = serde_json::json!({"tag": 9, "data": {"assign_card_request": {
            "card_id": 3_735_928_559u64, "signed": true, "sign_key": 0,
        }}});
        device
            .send(tungstenite::Message::text(assign.to_string()))
            .await
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&read_request(&mut backend).await).unwrap();
        assert_eq!(request["type"], "AssignCard");
        assert_eq!(
            request["data"],
            serde_json::json!({"espId": DEVICE_ID, "cardId": "3735928559", "signed": true})
        );
        let reply = serde_json::json!({"tag": request["tag"], "type": "AssignCardResp",
            "data": {"line1": "Card assigned", "line2": "Zoë Łąkowska"}});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            let Ok(packet) =
                serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap_or(""))
            else {
                return false;
            };
            packet["tag"] == 9
                && packet["data"]["assign_card_response"]
                    == serde_json::json!({"line1": "Card assigned", "line2": "Zoe Lakowska"})
        })
        .await;

        // the backend's error reaches the station as an ApiError with the request's tag
        let assign = serde_json::json!({"tag": 10, "data": {"assign_card_request": {
            "card_id": 3_735_928_559u64, "signed": false, "sign_key": 0,
        }}});
        device
            .send(tungstenite::Message::text(assign.to_string()))
            .await
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&read_request(&mut backend).await).unwrap();
        assert_eq!(request["data"]["signed"], false);
        let reply = serde_json::json!({"tag": request["tag"], "type": "Error",
            "data": {"message": "Card already assigned", "shouldResetTime": true}});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            let Ok(packet) = serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap_or(""))
            else {
                return false;
            };
            packet["tag"] == 10
                && packet["data"]["api_error"]
                    == serde_json::json!({"error": "Card already assigned", "should_reset_time": false})
        })
        .await;

        // a phone's proof goes to the backend hex-encoded, for a competitor and for attendance
        let mut public_key = vec![0x02];
        public_key.extend([0xab; 32]);
        let phone = serde_json::json!({
            "public_key": public_key, "nonce": vec![0x01; 16], "signature": vec![0xcd; 64],
        });
        let phone_hex = serde_json::json!({
            "publicKey": format!("02{}", "ab".repeat(32)),
            "nonce": "01".repeat(16),
            "signature": "cd".repeat(64),
        });

        let tap = serde_json::json!({"tag": 11, "data": {"card_info_request": {
            "card_id": 42, "is_competitor": true, "sign_key": 0, "phone": phone,
        }}});
        device
            .send(tungstenite::Message::text(tap.to_string()))
            .await
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&read_request(&mut backend).await).unwrap();
        assert_eq!(request["type"], "PersonInfo");
        assert_eq!(request["data"]["phone"], phone_hex);
        let reply = serde_json::json!({"tag": request["tag"], "type": "Error",
            "data": {"message": "Phone not linked", "shouldResetTime": false}});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            frame
                .to_text()
                .is_ok_and(|t| t.contains(r#""tag":11"#) && t.contains("Phone not linked"))
        })
        .await;

        let tap = serde_json::json!({"tag": 12, "data": {"card_info_request": {
            "card_id": 42, "is_competitor": true, "attendance_device": true, "sign_key": 0,
            "phone": phone,
        }}});
        device
            .send(tungstenite::Message::text(tap.to_string()))
            .await
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&read_request(&mut backend).await).unwrap();
        assert_eq!(request["type"], "CreateAttendance");
        assert_eq!(request["data"]["phone"], phone_hex);
        let reply = serde_json::json!({"tag": request["tag"], "type": "Empty"});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            frame
                .to_text()
                .is_ok_and(|t| t.contains(r#""tag":12"#) && t.contains("attendance_marked"))
        })
        .await;

        // the backend refusing attendance reaches the station as an ApiError
        let tap = serde_json::json!({"tag": 13, "data": {"card_info_request": {
            "card_id": 42, "is_competitor": true, "attendance_device": true, "sign_key": 0,
        }}});
        device
            .send(tungstenite::Message::text(tap.to_string()))
            .await
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_str(&read_request(&mut backend).await).unwrap();
        assert_eq!(request["type"], "CreateAttendance");
        assert!(request["data"].get("phone").is_none());
        let reply = serde_json::json!({"tag": request["tag"], "type": "Error",
            "data": {"message": "Card not found", "shouldResetTime": false}});
        backend
            .write_all(reply.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        wait_for_frame(&mut device, |frame| {
            let Ok(packet) =
                serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap_or(""))
            else {
                return false;
            };
            packet["tag"] == 13
                && packet["data"]["api_error"]
                    == serde_json::json!({"error": "Card not found", "should_reset_time": false})
        })
        .await;

        // a proof with the wrong lengths is refused at the station and never reaches the backend
        let tap = serde_json::json!({"tag": 14, "data": {"card_info_request": {
            "card_id": 42, "is_competitor": true, "sign_key": 0,
            "phone": {"public_key": vec![2; 32], "nonce": vec![1; 16], "signature": vec![3; 64]},
        }}});
        device
            .send(tungstenite::Message::text(tap.to_string()))
            .await
            .unwrap();
        wait_for_frame(&mut device, |frame| {
            let Ok(packet) = serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap_or(""))
            else {
                return false;
            };
            packet["tag"] == 14
                && packet["data"]["api_error"]
                    == serde_json::json!({"error": "Phone tap failed, try again", "should_reset_time": false})
        })
        .await;
        let nothing_sent = timeout(Duration::from_millis(200), read_request(&mut backend)).await;
        assert!(nothing_sent.is_err(), "the refused tap reached the backend");

        // ServerStatus parked on the state lock must not take outgoing requests down with it
        let reader = state.inner.read().await;
        let status = serde_json::json!({"type": "ServerStatus", "data": {
            "shouldUpdate": true, "devices": [], "translations": [], "defaultLocale": "en",
            "fkmToken": 1, "secureRfid": false, "autoSetup": false, "soundEnabled": false,
        }});
        backend
            .write_all(status.to_string().as_bytes())
            .await
            .unwrap();
        backend.write_u8(0).await.unwrap();
        let status_parked = async {
            while state.inner.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        };
        timeout(TIMEOUT, status_parked).await.expect("status lost");

        let request =
            crate::UNIX_SOCKET.send_async_request(UnixRequestData::RequestToConnectDevice {
                esp_id: DEVICE_ID,
                sign_key: 0,
                hw: "v4".to_string(),
                r#type: "STATION".to_string(),
            });
        timeout(TIMEOUT, request)
            .await
            .expect("request blocked behind ServerStatus")
            .unwrap();

        drop(reader);
        assert!(state.inner.read().await.should_update);
    }
}
