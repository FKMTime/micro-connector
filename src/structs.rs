use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use unix_utils::{
    SnapshotData, TestPacketData,
    request::{BluetoothState, UnixPhoneProof},
    response::{PossibleGroup, TranslationLocale},
};

use crate::updater::Firmware;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TimerPacket {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<u64>,
    pub data: TimerPacketInner,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum TimerPacketInner {
    StartUpdate {
        version: String,
        build_time: u64, // NOT USED
        size: u32,
        crc: u32,
        firmware: String,
    },
    Solve {
        solve_time: u64,
        penalty: i64,
        competitor_id: u64,
        judge_id: u64,
        timestamp: u64,
        session_id: String, // UUID
        delegate: bool,
        inspection_time: i64,
        group_id: String,
        sign_key: u32,
    },
    SolveConfirm {
        competitor_id: u64,
        session_id: String,
        message: String,
    },
    DelegateResponse {
        should_scan_cards: bool,

        #[serde(skip_serializing_if = "Option::is_none")]
        solve_time: Option<u64>,

        #[serde(skip_serializing_if = "Option::is_none")]
        penalty: Option<i64>,
    },
    ApiError {
        error: String,
        should_reset_time: bool,
    },
    CustomMessage {
        line1: String,
        line2: String,
    },
    CardInfoRequest {
        card_id: u64,
        is_competitor: bool,

        #[serde(skip_serializing_if = "Option::is_none")]
        attendance_device: Option<bool>,

        sign_key: u32,

        /// Sent when a phone is tapped instead of a card.
        #[serde(skip_serializing_if = "Option::is_none")]
        phone: Option<PhoneProof>,
    },
    CardInfoResponse {
        card_id: u64,
        display: String,
        country_iso2: String,
        can_compete: bool,
        possible_groups: Vec<PossibleGroup>,
    },
    AttendanceMarked,
    DeviceSettings {
        added: bool,
        locales: Vec<TranslationLocale>,
        default_locale: String,
        fkm_token: i32,
        secure_rfid: bool,
        auto_setup: bool,
        sound_enabled: bool,
        /// Left out when unset, so the station keeps its own menu volume.
        #[serde(skip_serializing_if = "Option::is_none")]
        volume: Option<u8>,
    },
    Battery {
        level: Option<f64>,
        voltage: Option<f64>,
    },
    Add {
        firmware: String,
        sign_key: u32,
    },
    EpochTime {
        current_epoch: u64,
    },
    SetDeviceSettings {
        volume: Option<u8>,
    },
    DumpCrashLog,
    /// Card mode (SPEC-015): while enabled, the station shows the two lines and sends each card
    /// tapped on it as `AssignCardRequest`; it leaves the mode by itself after `lease_s`.
    CardAssignMode {
        enabled: bool,
        line1: String,
        line2: String,
        lease_s: u32,
    },
    AssignCardRequest {
        card_id: u64,
        signed: bool,
        sign_key: u32,
    },
    AssignCardResponse {
        line1: String,
        line2: String,
    },

    // packet for end to end testing
    TestPacket(TestPacketData),
    TestAck(SnapshotData),
}

/// Proof a phone tapped on a station sends with its id: checked for length and passed to the
/// backend hex-encoded.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PhoneProof {
    /// Compressed P-256 public key, 33 bytes
    pub public_key: Vec<u8>,
    /// 16 bytes
    pub nonce: Vec<u8>,
    /// r and s, 64 bytes
    pub signature: Vec<u8>,
}

impl PhoneProof {
    pub const PUBLIC_KEY_LEN: usize = 33;
    pub const NONCE_LEN: usize = 16;
    pub const SIGNATURE_LEN: usize = 64;

    /// Hex-encodes the proof for the backend; `None` when a field has the wrong length.
    pub fn to_unix(&self) -> Option<UnixPhoneProof> {
        if self.public_key.len() != Self::PUBLIC_KEY_LEN
            || self.nonce.len() != Self::NONCE_LEN
            || self.signature.len() != Self::SIGNATURE_LEN
        {
            return None;
        }

        Some(UnixPhoneProof {
            public_key: hex(&self.public_key),
            nonce: hex(&self.nonce),
            signature: hex(&self.signature),
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone)]
pub enum BroadcastPacket {
    Build,
    Resp((u32, TimerPacket)),
    UpdateDeviceSettings,
    ForceUpdate((String, Firmware)),
}

#[derive(Debug, Clone)]
pub struct SharedAppState {
    pub inner: std::sync::Arc<tokio::sync::RwLock<AppState>>,
    pub dev_mode: bool,
    pub connected_devices: ConnectedDevices,
    /// `None` until the first check. A watch, not a queue: the socket task always sends the
    /// latest state, never one that got old while the backend was away.
    bluetooth: tokio::sync::watch::Sender<Option<BluetoothState>>,
    bc: tokio::sync::broadcast::Sender<BroadcastPacket>,
}

#[derive(Debug, Clone)]
pub struct AppState {
    /// Set by the first `ServerStatus` and never cleared: until then there are no sign keys, and
    /// a device that connects gets no `RandomSigned` and stays untrusted for the whole session.
    pub server_status_received: bool,
    pub should_update: bool,
    pub devices_settings: HashMap<u32, DeviceSettings>,
    pub locales: Vec<TranslationLocale>,
    pub default_locale: String,
    pub fkm_token: i32,
    pub secure_rfid: bool,
    pub auto_setup: bool,
    pub sound_enabled: bool,
    pub buzzer_volume: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceSettings {
    pub sign_key: Option<u32>,
    /// Overrides the competition's `sound_enabled` for this station when set.
    pub sound_enabled: Option<bool>,
}

impl AppState {
    /// Whether a station beeps on a card scan: the competition's switch, unless the backend
    /// muted this station (blindfolded rounds).
    pub fn station_sound_enabled(&self, settings: Option<&DeviceSettings>) -> bool {
        self.sound_enabled && settings.and_then(|s| s.sound_enabled).unwrap_or(true)
    }
}

/// Devices with a live websocket connection, each with its open connections: a device can
/// reconnect before its old connection is dropped, and closing the old one must not hide the
/// new one.
///
/// Kept out of `AppState` because [`ConnectionGuard`] updates it from `Drop`, which can't await.
/// The lock is only ever held inside the methods below, never across an await.
#[derive(Debug, Clone, Default)]
pub struct ConnectedDevices(Arc<Mutex<ConnectionMap>>);

#[derive(Debug, Default)]
struct ConnectionMap {
    next_id: u64,
    /// Oldest connection first, with the address it came from when known
    devices: HashMap<u32, Vec<(u64, Option<IpAddr>)>>,
}

/// Marks a device as connected until dropped, so every way out of a connection task clears it.
#[must_use = "the device stops counting as connected when this is dropped"]
#[derive(Debug)]
pub struct ConnectionGuard {
    devices: ConnectedDevices,
    esp_id: u32,
    connection_id: u64,
}

impl ConnectedDevices {
    fn map(&self) -> MutexGuard<'_, ConnectionMap> {
        // no panic can leave the map half updated, and this also runs in Drop during an unwind
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn track(&self, esp_id: u32, peer: Option<IpAddr>) -> ConnectionGuard {
        let mut map = self.map();
        let connection_id = map.next_id;
        map.next_id += 1;
        map.devices
            .entry(esp_id)
            .or_default()
            .push((connection_id, peer));

        ConnectionGuard {
            devices: self.clone(),
            esp_id,
            connection_id,
        }
    }

    pub fn contains(&self, esp_id: u32) -> bool {
        self.map().devices.contains_key(&esp_id)
    }

    /// Each connected device with the address of its newest connection that has one
    pub fn peers(&self) -> Vec<(u32, IpAddr)> {
        self.map()
            .devices
            .iter()
            .filter_map(|(&esp_id, connections)| {
                let peer = connections.iter().rev().find_map(|&(_, peer)| peer)?;
                Some((esp_id, peer))
            })
            .collect()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut map = self.devices.map();
        if let Some(connections) = map.devices.get_mut(&self.esp_id) {
            connections.retain(|&(id, _)| id != self.connection_id);
            if connections.is_empty() {
                map.devices.remove(&self.esp_id);
            }
        }
    }
}

impl SharedAppState {
    pub async fn new(dev_mode: bool) -> Self {
        let (bc, _) = tokio::sync::broadcast::channel(1024);

        Self {
            dev_mode,
            connected_devices: ConnectedDevices::default(),
            bluetooth: tokio::sync::watch::Sender::new(None),
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(AppState {
                server_status_received: false,
                should_update: false,
                devices_settings: HashMap::new(),
                locales: Vec::new(),
                default_locale: "en".to_string(),
                fkm_token: 0,
                secure_rfid: false,
                auto_setup: false,
                sound_enabled: true,
                buzzer_volume: None,
            })),
            bc,
        }
    }

    /// Every connected station listens, so a send only fails when none is connected, and
    /// then there is nobody to deliver to: that is not an error.
    fn broadcast(&self, packet: BroadcastPacket) {
        _ = self.bc.send(packet);
    }

    pub async fn build_broadcast(&self) {
        self.broadcast(BroadcastPacket::Build);
    }

    pub async fn force_update(&self, hw: String, firmware: Firmware) {
        self.broadcast(BroadcastPacket::ForceUpdate((hw, firmware)));
    }

    pub async fn device_settings_broadcast(&self) {
        self.broadcast(BroadcastPacket::UpdateDeviceSettings);
        self.broadcast(BroadcastPacket::Build);
    }

    pub async fn send_timer_packet(&self, esp_id: u32, packet: TimerPacket) {
        self.broadcast(BroadcastPacket::Resp((esp_id, packet)));
    }

    /// Returns whether this changed the state; the backend is only told when it did.
    pub fn set_bluetooth(&self, bluetooth: BluetoothState) -> bool {
        self.bluetooth
            .send_if_modified(|current| current.replace(bluetooth) != Some(bluetooth))
    }

    pub fn watch_bluetooth(&self) -> tokio::sync::watch::Receiver<Option<BluetoothState>> {
        self.bluetooth.subscribe()
    }

    pub async fn get_bc(&self) -> tokio::sync::broadcast::Receiver<BroadcastPacket> {
        self.bc.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE_ID: u32 = 1;
    const OTHER_DEVICE_ID: u32 = 2;

    fn group_sent_to_station(backend_group: &str) -> serde_json::Value {
        let group: PossibleGroup = serde_json::from_str(backend_group).unwrap();
        let packet = TimerPacket {
            tag: None,
            data: TimerPacketInner::CardInfoResponse {
                card_id: 1,
                display: "d".to_string(),
                country_iso2: "PL".to_string(),
                can_compete: true,
                possible_groups: vec![group],
            },
        };
        let json = serde_json::to_value(&packet).unwrap();
        json["data"]["card_info_response"]["possible_groups"][0].clone()
    }

    #[test]
    fn max_penalty_reaches_the_station() {
        let group = group_sent_to_station(
            r#"{"groupId":"clock-r1-g1","name":"Clock R1","useInspection":true,"secondaryText":null,"limit":null,"maxPenalty":14}"#,
        );
        assert_eq!(group["maxPenalty"], 14);
    }

    #[test]
    fn max_penalty_is_left_out_when_the_backend_omits_it() {
        let group = group_sent_to_station(
            r#"{"groupId":"333-r1-g1","name":"3x3 R1","useInspection":true,"secondaryText":null,"limit":null}"#,
        );
        assert!(group.get("maxPenalty").is_none());
    }

    #[test]
    fn device_counts_as_connected_while_the_guard_lives() {
        let devices = ConnectedDevices::default();
        assert!(!devices.contains(DEVICE_ID));

        let guard = devices.track(DEVICE_ID, None);
        assert!(devices.contains(DEVICE_ID));
        assert!(!devices.contains(OTHER_DEVICE_ID));

        drop(guard);
        assert!(!devices.contains(DEVICE_ID));
    }

    #[test]
    fn closing_an_old_connection_keeps_the_newer_one() {
        let devices = ConnectedDevices::default();
        let old = devices.track(DEVICE_ID, None);
        let new = devices.track(DEVICE_ID, None);

        drop(old);
        assert!(devices.contains(DEVICE_ID));

        drop(new);
        assert!(!devices.contains(DEVICE_ID));
    }

    #[test]
    fn connections_can_close_in_any_order() {
        let devices = ConnectedDevices::default();
        let old = devices.track(DEVICE_ID, None);
        let new = devices.track(DEVICE_ID, None);

        drop(new);
        assert!(devices.contains(DEVICE_ID));

        drop(old);
        assert!(!devices.contains(DEVICE_ID));
    }

    #[test]
    fn peer_is_the_newest_connection_with_an_address() {
        let old_ip: IpAddr = "10.0.0.21".parse().unwrap();
        let new_ip: IpAddr = "10.0.0.22".parse().unwrap();
        let devices = ConnectedDevices::default();
        let old = devices.track(DEVICE_ID, Some(old_ip));
        let new = devices.track(DEVICE_ID, Some(new_ip));
        let _no_address = devices.track(OTHER_DEVICE_ID, None);

        assert_eq!(devices.peers(), [(DEVICE_ID, new_ip)]);

        drop(new);
        assert_eq!(devices.peers(), [(DEVICE_ID, old_ip)]);

        drop(old);
        assert!(devices.peers().is_empty());
    }

    #[tokio::test]
    async fn panic_in_a_connection_task_clears_the_device() {
        let devices = ConnectedDevices::default();

        let task_devices = devices.clone();
        let task = tokio::spawn(async move {
            let _connected = task_devices.track(DEVICE_ID, None);
            panic!("connection task failed");
        });

        assert!(task.await.unwrap_err().is_panic());
        assert!(!devices.contains(DEVICE_ID));
    }

    #[tokio::test]
    async fn aborted_connection_task_clears_the_device() {
        let devices = ConnectedDevices::default();

        let task_devices = devices.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _connected = task_devices.track(DEVICE_ID, None);
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        assert!(devices.contains(DEVICE_ID));

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!devices.contains(DEVICE_ID));
    }

    #[test]
    fn station_sound_follows_the_competition_unless_muted() {
        let mut state = AppState {
            server_status_received: true,
            should_update: false,
            devices_settings: HashMap::new(),
            locales: Vec::new(),
            default_locale: "en".to_string(),
            fkm_token: 0,
            secure_rfid: false,
            auto_setup: false,
            sound_enabled: true,
            buzzer_volume: None,
        };
        let muted = DeviceSettings {
            sign_key: None,
            sound_enabled: Some(false),
        };

        assert!(state.station_sound_enabled(None));
        assert!(state.station_sound_enabled(Some(&DeviceSettings::default())));
        assert!(!state.station_sound_enabled(Some(&muted)));

        state.sound_enabled = false;
        let unmuted = DeviceSettings {
            sign_key: None,
            sound_enabled: Some(true),
        };
        assert!(!state.station_sound_enabled(Some(&unmuted)));
    }

    #[test]
    fn card_assign_mode_reaches_the_station_as_snake_case() {
        let packet = TimerPacket {
            tag: None,
            data: TimerPacketInner::CardAssignMode {
                enabled: true,
                line1: "Assign card to".to_string(),
                line2: "Tobin Ashgrove".to_string(),
                lease_s: 90,
            },
        };

        assert_eq!(
            serde_json::to_value(&packet).unwrap(),
            serde_json::json!({"data": {"card_assign_mode": {
                "enabled": true, "line1": "Assign card to", "line2": "Tobin Ashgrove", "lease_s": 90,
            }}})
        );
    }

    fn phone_proof() -> PhoneProof {
        let mut public_key = vec![0x03];
        public_key.extend(0..32);
        PhoneProof {
            public_key,
            nonce: vec![0xfe; 16],
            signature: (0..64).collect(),
        }
    }

    #[test]
    fn card_info_request_reads_a_phone_proof() {
        let proof = phone_proof();
        let json = serde_json::json!({"tag": 3, "data": {"card_info_request": {
            "card_id": 42, "is_competitor": true, "sign_key": 1234,
            "phone": {
                "public_key": proof.public_key,
                "nonce": proof.nonce,
                "signature": proof.signature,
            },
        }}});

        let packet: TimerPacket = serde_json::from_value(json).unwrap();
        let TimerPacketInner::CardInfoRequest { phone, .. } = packet.data else {
            panic!("not CardInfoRequest: {:?}", packet.data);
        };
        assert_eq!(phone, Some(proof));
    }

    #[test]
    fn card_info_request_without_a_phone_proof() {
        let packet: TimerPacket = serde_json::from_str(
            r#"{"data":{"card_info_request":{"card_id":42,"is_competitor":false,"attendance_device":true,"sign_key":1234}}}"#,
        )
        .unwrap();

        let TimerPacketInner::CardInfoRequest { phone, .. } = packet.data else {
            panic!("not CardInfoRequest: {:?}", packet.data);
        };
        assert_eq!(phone, None);
    }

    #[test]
    fn phone_proof_is_hex_encoded_for_the_backend() {
        let unix = phone_proof().to_unix().unwrap();

        assert_eq!(
            unix.public_key,
            "03000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        );
        assert_eq!(unix.nonce, "fe".repeat(16));
        assert_eq!(
            unix.signature,
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
             202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f"
        );
    }

    #[test]
    fn phone_proof_with_a_wrong_length_is_dropped() {
        let short_key = PhoneProof {
            public_key: vec![0x02; 32],
            ..phone_proof()
        };
        let long_nonce = PhoneProof {
            nonce: vec![0; 17],
            ..phone_proof()
        };
        let empty_signature = PhoneProof {
            signature: vec![],
            ..phone_proof()
        };

        assert_eq!(short_key.to_unix(), None);
        assert_eq!(long_nonce.to_unix(), None);
        assert_eq!(empty_signature.to_unix(), None);
    }

    #[test]
    fn assign_card_request_is_read_from_the_station() {
        let packet: TimerPacket = serde_json::from_str(
            r#"{"tag":7,"data":{"assign_card_request":{"card_id":3735928559,"signed":true,"sign_key":1234}}}"#,
        )
        .unwrap();

        assert_eq!(packet.tag, Some(7));
        let TimerPacketInner::AssignCardRequest {
            card_id,
            signed,
            sign_key,
        } = packet.data
        else {
            panic!("not AssignCardRequest: {:?}", packet.data);
        };
        assert_eq!(card_id, 3_735_928_559);
        assert!(signed);
        assert_eq!(sign_key, 1234);
    }

    #[test]
    fn assign_card_response_keeps_the_request_tag() {
        let packet = TimerPacket {
            tag: Some(7),
            data: TimerPacketInner::AssignCardResponse {
                line1: "Card assigned".to_string(),
                line2: "Tobin Ashgrove".to_string(),
            },
        };

        assert_eq!(
            serde_json::to_value(&packet).unwrap(),
            serde_json::json!({"tag": 7, "data": {"assign_card_response": {
                "line1": "Card assigned", "line2": "Tobin Ashgrove",
            }}})
        );
    }

    #[test]
    fn volume_is_left_out_of_device_settings_when_unset() {
        let settings = |volume| TimerPacketInner::DeviceSettings {
            added: true,
            locales: Vec::new(),
            default_locale: "en".to_string(),
            fkm_token: 0,
            secure_rfid: false,
            auto_setup: false,
            sound_enabled: true,
            volume,
        };
        let json = |volume| serde_json::to_value(settings(volume)).unwrap();

        assert!(json(None)["device_settings"].get("volume").is_none());
        assert_eq!(json(Some(0))["device_settings"]["volume"], 0);
    }
}
