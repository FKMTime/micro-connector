use crate::SnapshotData;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct UnixRequest {
    pub tag: Option<u32>,

    #[serde(flatten)]
    pub data: UnixRequestData,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "type", content = "data")]
#[serde(rename_all_fields = "camelCase")]
pub enum UnixRequestData {
    PersonInfo {
        card_id: String,
        is_competitor: bool,
        esp_id: u32,
    },
    AutoSetupSettings,
    CreateAttendance {
        card_id: String,
        esp_id: u32,
    },
    EnterAttempt {
        value: u64,
        value_ms: u64,
        penalty: i64,
        solved_at: String,
        esp_id: u32,
        judge_id: String,
        competitor_id: String,
        is_delegate: bool,
        session_id: String,
        inspection_time: i64,
        group_id: String,
    },
    UpdateBatteryPercentage {
        esp_id: u32,
        battery_percentage: u8,
    },
    DeviceConnected {
        esp_id: u32,
        firmware_version: String,
    },
    RequestToConnectDevice {
        esp_id: u32,
        sign_key: u32,
        hw: String,

        #[serde(rename = "type")]
        r#type: String,
    },
    CurrentTimeInfo {
        esp_id: u32,
        time: Option<u64>,
        inspection: Option<u64>,
        competitor: Option<u64>,
        group_id: Option<String>,
        session_id: Option<String>,
        /// `None` (sent as `null`) for firmware that doesn't report live state
        timer_running: Option<bool>,
        inspection_running: Option<bool>,
        /// Station's Wi-Fi signal in dBm; `None` (sent as `null`) when it reports none
        rssi: Option<i8>,
        /// Penalty the judge picked before submitting: seconds added or `-1` for DNF; `None`
        /// (sent as `null`) until one is picked or when the firmware doesn't report it
        penalty: Option<i8>,
    },
    /// What the access point reports about a station, when the connector runs on it.
    /// Sent without waiting for a reply: older backends don't answer it.
    StationLink {
        esp_id: u32,
        /// dBm, as the access point hears the station
        ap_signal: Option<i8>,
        tx_bitrate_kbps: Option<u32>,
        /// Retries per 100 packets sent to the station since the previous reading
        tx_retries_percent: Option<u32>,
    },
    TestAck {
        esp_id: u32,
        snapshot: SnapshotData,
    },
    /// A card tapped on a station in card mode (SPEC-015): the backend assigns it to the person
    /// the organizer picked in the panel.
    AssignCard {
        esp_id: u32,
        card_id: String,
        signed: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assign_card_is_tagged_and_camel_case() {
        let req = UnixRequest {
            tag: Some(7),
            data: UnixRequestData::AssignCard {
                esp_id: 1,
                card_id: 3_735_928_559u64.to_string(),
                signed: true,
            },
        };

        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({
                "type": "AssignCard",
                "tag": 7,
                "data": {"espId": 1, "cardId": "3735928559", "signed": true},
            })
        );
    }
}
