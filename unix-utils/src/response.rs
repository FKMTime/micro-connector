use crate::TestPacketData;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct UnixResponse {
    pub error: Option<bool>,
    pub tag: Option<u32>,

    #[serde(flatten)]
    pub data: Option<UnixResponseData>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AutoSetupSettings {
    pub ssid: String,
    pub psk: String,
    pub data: AutoSetupData,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AutoSetupData {
    pub mdns: bool,

    // the backend sends `wsUrl`, the firmware reads `ws_url`
    #[serde(alias = "wsUrl")]
    pub ws_url: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", content = "data")]
#[serde(rename_all_fields = "camelCase")]
pub enum UnixResponseData {
    AutoSetupSettingsResp(AutoSetupSettings),
    ServerStatus(CompetitionStatusResp),
    EnterAttemptResp {
        message: String,
    },
    PersonInfoResp {
        id: String,
        registrant_id: Option<i64>,
        name: String,
        wca_id: Option<String>,
        country_iso2: Option<String>,
        gender: String,
        can_compete: bool,
        possible_groups: Vec<PossibleGroup>,
    },
    CustomMessage {
        esp_id: u32,
        line1: String,
        line2: String,
    },
    Error {
        message: String,
        should_reset_time: bool,
    },
    Success {
        message: String,
    },
    IncidentResolved {
        esp_id: u32,
        should_scan_cards: bool,
        attempt: IncidentAttempt,
    },
    TestPacket {
        esp_id: u32,
        data: TestPacketData,
    },
    Empty,
    UploadFirmware {
        file_name: String,
        file_data: String,
    },
    SetDeviceSettings {
        devices: Vec<u32>,
        volume: Option<u8>,
    },
    /// Puts one station in or out of card mode (SPEC-015), where a tapped card is assigned to
    /// the person named on its screen. The station leaves it by itself after `lease_seconds`.
    CardAssignMode {
        esp_id: u32,
        enabled: bool,
        line1: String,
        line2: String,
        lease_seconds: u32,
    },
    AssignCardResp {
        line1: String,
        line2: String,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TranslationLocale {
    pub locale: String,
    pub translations: Vec<TranslationRecord>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TranslationRecord {
    pub key: String,
    pub translation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompetitionStatusResp {
    pub should_update: bool,
    pub devices: Vec<CompetitionStatusDevice>,
    pub translations: Vec<TranslationLocale>,
    pub default_locale: String,
    pub fkm_token: i32,
    pub secure_rfid: bool,
    pub auto_setup: bool,
    pub sound_enabled: bool,
    /// Buzzer volume for every station; `None` (or a backend that doesn't send it) leaves each
    /// station on its own menu volume.
    #[serde(default)]
    pub buzzer_volume: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompetitionStatusDevice {
    pub esp_id: u32,
    pub sign_key: Option<u32>,
    /// Whether this station beeps on a card scan, e.g. off during blindfolded rounds; `None`
    /// (or a backend that doesn't send it) follows the competition's `sound_enabled`.
    #[serde(default)]
    pub sound_enabled: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PossibleGroup {
    pub group_id: String,
    pub name: String,
    pub use_inspection: bool,
    pub secondary_text: Option<String>,
    pub limit: Option<u64>,
    /// Highest time penalty for the event, in seconds; passed through to the station.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_penalty: Option<u8>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiSettings {
    pub wifi_ssid: String,
    pub wifi_password: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IncidentAttempt {
    pub session_id: String,
    pub penalty: Option<i64>,
    pub value: Option<u64>,
}

impl Default for CompetitionStatusResp {
    fn default() -> Self {
        Self {
            should_update: true,
            devices: Vec::new(),
            translations: Vec::new(),
            default_locale: "en".to_string(),
            fkm_token: 0,
            secure_rfid: false,
            auto_setup: false,
            sound_enabled: true,
            buzzer_volume: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(backend_json: &str) -> serde_json::Value {
        let settings: AutoSetupSettings = serde_json::from_str(backend_json).unwrap();
        serde_json::to_value(settings).unwrap()
    }

    #[test]
    fn auto_setup_ws_url_reaches_firmware_as_snake_case() {
        let device_json =
            relay(r#"{"ssid":"s","psk":"p","data":{"mdns":false,"wsUrl":"wss://10.0.0.1:8080"}}"#);

        assert_eq!(device_json["data"]["ws_url"], "wss://10.0.0.1:8080");
        assert!(device_json["data"].get("wsUrl").is_none());
    }

    #[test]
    fn card_assign_mode_is_read_from_the_backend() {
        let resp: UnixResponse = serde_json::from_str(
            r#"{"type":"CardAssignMode","data":{"espId":1,"enabled":true,"line1":"Assign card to","line2":"Tobin Ashgrove","leaseSeconds":90},"tag":null}"#,
        )
        .unwrap();

        assert_eq!(resp.tag, None);
        let Some(UnixResponseData::CardAssignMode {
            esp_id,
            enabled,
            line1,
            line2,
            lease_seconds,
        }) = resp.data
        else {
            panic!("not CardAssignMode: {:?}", resp.data);
        };
        assert_eq!(esp_id, 1);
        assert!(enabled);
        assert_eq!(line1, "Assign card to");
        assert_eq!(line2, "Tobin Ashgrove");
        assert_eq!(lease_seconds, 90);
    }

    #[test]
    fn assign_card_resp_is_read_with_its_tag() {
        let resp: UnixResponse = serde_json::from_str(
            r#"{"type":"AssignCardResp","data":{"line1":"Card assigned","line2":"Tobin Ashgrove"},"tag":7}"#,
        )
        .unwrap();

        assert_eq!(resp.tag, Some(7));
        let Some(UnixResponseData::AssignCardResp { line1, line2 }) = resp.data else {
            panic!("not AssignCardResp: {:?}", resp.data);
        };
        assert_eq!(line1, "Card assigned");
        assert_eq!(line2, "Tobin Ashgrove");
    }

    #[test]
    fn auto_setup_accepts_null_ws_url() {
        let device_json = relay(r#"{"ssid":"s","psk":"p","data":{"mdns":true,"wsUrl":null}}"#);

        assert!(device_json["data"]["ws_url"].is_null());
    }
}
