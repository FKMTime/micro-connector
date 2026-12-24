use crate::adapter::BleAdapter;
use crate::structs::SharedAppState;
use anyhow::Result;
use btleplug::api::{Central, Manager as _, Peripheral, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::{Instant, timeout};
use unix_utils::request::BluetoothState;

//const FKM_UUID: uuid::Uuid = uuid::uuid!("f254a578-ef88-4372-b5f5-5ecf87e65884");
const SET_WIFI_UUID: uuid::Uuid = uuid::uuid!("bcd7e573-b0b2-4775-83c0-acbf3aaf210c");
const FKM_NAME_PREFIX: &str = "FKM-";

/// Firmware advertises `FKM-{:X}` of the same id it connects to the websocket with.
fn parse_device_id(local_name: &str) -> Option<u32> {
    let hex_id = local_name.strip_prefix(FKM_NAME_PREFIX)?;

    // from_str_radix alone would also take a leading `+`
    if !hex_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    u32::from_str_radix(hex_id, 16).ok()
}

/// Whether a scanned device is worth a write. A device online over websocket stopped listening
/// on bluetooth, so writing to it only burns a full timeout. This is checked against live
/// connections only, with no memory of past writes: a reset device, or one given a wrong wifi
/// password, has to be retried on the next pass.
fn should_setup_device(state: &SharedAppState, local_name: &str) -> bool {
    if !local_name.starts_with(FKM_NAME_PREFIX) {
        return false;
    }

    let connected =
        parse_device_id(local_name).is_some_and(|id| state.connected_devices.contains(id));
    if connected {
        tracing::trace!("Skipping \"{local_name}\": already connected");
    }

    !connected
}

/// BlueZ also lists devices cached from earlier scans. One it didn't hear in this scan has no rssi:
/// it left setup mode (usually because it already got its settings), so connecting to it can only
/// time out and holds up the rest of the pass.
fn heard_in_this_scan(local_name: &str, rssi: Option<i16>) -> bool {
    if rssi.is_none() {
        tracing::trace!("Skipping \"{local_name}\": not heard in this scan");
    }

    rssi.is_some()
}

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// btleplug itself waits 30 s for a stack that hangs
const FIND_ADAPTER_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn start_bluetooth_task(state: SharedAppState) {
    let adapter_api = crate::adapter::adapter_api_url();
    let client = reqwest::Client::new();
    if let Ok(res) = client.get(&adapter_api).send().await
        && res.status().is_success()
    {
        state.set_bluetooth(BluetoothState::Ok);
        tokio::task::spawn(async move {
            let mut ble_adapter = BleAdapter::new(client, adapter_api);
            loop {
                if let Err(e) = adapter_bluetooth_task(&state, &mut ble_adapter).await {
                    tracing::error!("Adapter Bluetooth task failed: {:?}", e);
                }

                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        return;
    }

    tokio::task::spawn(async move { bluetooth_task(&state, HostBluetooth::default()).await });
}

/// The host's Bluetooth, apart so the task can be tested without an adapter.
trait Bluetooth {
    /// Whether there is an adapter. An error means the Bluetooth stack can't be reached.
    async fn find_adapter(&mut self) -> Result<bool>;
    /// One scan with the adapter found last, and a write to every device it heard
    async fn setup_pass(&mut self, state: &SharedAppState) -> Result<()>;
    /// Drops everything held from the stack, so the next lookup starts clean
    fn reset(&mut self);
}

/// Looks for an adapter on every tick, also while auto setup is off: the backend has to know
/// the state by the time someone turns it on. Never gives up, as the adapter or BlueZ can come
/// (back) at any time.
async fn bluetooth_task(state: &SharedAppState, mut bluetooth: impl Bluetooth) {
    let mut last_error = None;
    loop {
        let bluetooth_state = check_adapter(state, &mut bluetooth).await;
        if bluetooth_state == BluetoothState::Ok && state.inner.read().await.auto_setup {
            // the adapter is there, so a failed pass doesn't change the state
            let error = match bluetooth.setup_pass(state).await {
                Ok(()) => None,
                Err(e) => {
                    bluetooth.reset();
                    Some(format!("{e:?}"))
                }
            };

            // the log is on the router's flash: a pass failing the same way again adds nothing
            if let Some(error) = &error
                && last_error.as_ref() != Some(error)
            {
                tracing::error!("Bluetooth auto setup pass failed: {error}");
            }
            last_error = error;
        }

        tokio::time::sleep(CHECK_INTERVAL).await;
    }
}

async fn check_adapter(state: &SharedAppState, bluetooth: &mut impl Bluetooth) -> BluetoothState {
    let found = timeout(FIND_ADAPTER_TIMEOUT, bluetooth.find_adapter())
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in {FIND_ADAPTER_TIMEOUT:?}")));

    let (bluetooth_state, reason) = match found {
        Ok(true) => (BluetoothState::Ok, String::new()),
        Ok(false) => (BluetoothState::NoAdapter, "none listed".to_string()),
        Err(e) => {
            bluetooth.reset();
            (BluetoothState::NoAdapter, format!("{e:?}"))
        }
    };

    if state.set_bluetooth(bluetooth_state) {
        match bluetooth_state {
            BluetoothState::Ok => tracing::info!("Bluetooth adapter found"),
            _ => tracing::error!("No Bluetooth adapter: {reason}"),
        }
    }

    bluetooth_state
}

/// A btleplug session, reused until something fails.
#[derive(Default)]
struct HostBluetooth {
    // before the runtime, which has to outlive them
    adapter: Option<Adapter>,
    manager: Option<Manager>,
    runtime: Option<SessionRuntime>,
}

/// Runs the task btleplug spawns for its D-Bus connection. That task holds the connection open
/// and can't be stopped, so dropping a `Manager` alone leaks the connection, and the bus only
/// allows a limited number per user. Stopping the runtime it runs on closes it.
struct SessionRuntime(Option<tokio::runtime::Runtime>);

impl SessionRuntime {
    fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("bluetooth")
            .enable_all()
            .build()?;
        Ok(Self(Some(runtime)))
    }

    async fn open_manager(&self) -> Result<Manager> {
        let runtime = self.0.as_ref().expect("only taken on drop");
        Ok(runtime.spawn(Manager::new()).await??)
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        // a plain drop would block, which panics inside async code
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

impl Bluetooth for HostBluetooth {
    async fn find_adapter(&mut self) -> Result<bool> {
        // On macOS there is always one, and every `adapters()` call starts another CoreBluetooth
        // thread
        if cfg!(target_os = "macos") && self.adapter.is_some() {
            return Ok(true);
        }

        let manager = match &self.manager {
            Some(manager) => manager,
            None => {
                let runtime = self.runtime.insert(SessionRuntime::new()?);
                self.manager.insert(runtime.open_manager().await?)
            }
        };

        // BlueZ lists adapters in no fixed order, so with several the first one picked stays. If
        // it is the one that went away, the next pass fails and the reset picks another.
        let mut adapters = manager.adapters().await?.into_iter();
        self.adapter = match (adapters.next(), self.adapter.take()) {
            (Some(_), Some(current)) => Some(current),
            (found, _) => found,
        };

        Ok(self.adapter.is_some())
    }

    async fn setup_pass(&mut self, state: &SharedAppState) -> Result<()> {
        let adapter = self
            .adapter
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No adapter"))?;
        scan_and_setup(state, adapter).await
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

async fn scan_and_setup(state: &SharedAppState, adapter: &Adapter) -> Result<()> {
    let filter = ScanFilter { services: vec![] };
    adapter.start_scan(filter).await?;

    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut found = Vec::new();
    for device in adapter.peripherals().await? {
        // one peripheral that went away shouldn't cost the rest of the pass
        let properties = match device.properties().await {
            Ok(Some(properties)) => properties,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!("Failed to read BT device properties: {:?}", e);
                continue;
            }
        };

        //let is_fkm = properties.services.contains(&FKM_UUID);
        let local_name = properties.local_name.unwrap_or_default();
        if !should_setup_device(state, &local_name)
            || !heard_in_this_scan(&local_name, properties.rssi)
        {
            continue;
        }

        tracing::info!("Found FKM device with name: \"{local_name}\"!");
        tracing::trace!("\"{local_name}\" rssi: {:?}", properties.rssi);
        found.push((device, local_name));
    }

    if !found.is_empty()
        && let Some(set_wifi_data) = load_set_wifi_data().await
    {
        for (device, local_name) in found {
            if let Err(e) = setup_bt_device(&device, &local_name, &set_wifi_data).await {
                tracing::error!("Failed to setup BT device \"{local_name}\": {:?}", e);
            }
        }
    }

    adapter.stop_scan().await?;
    Ok(())
}

async fn adapter_bluetooth_task(state: &SharedAppState, adapter: &mut BleAdapter) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if !state.inner.read().await.auto_setup {
            continue;
        }

        let Ok(scan_devices) = adapter.scan(Duration::from_secs(5)).await else {
            continue;
        };

        let found: Vec<_> = scan_devices
            .into_iter()
            .filter(|device| should_setup_device(state, &device.local_name))
            .collect();
        if found.is_empty() {
            continue;
        }

        let Some(set_wifi_data) = load_set_wifi_data().await else {
            continue;
        };

        for device in found {
            tracing::info!("Found FKM device with name: \"{}\"!", device.local_name);

            let res = adapter
                .write_to_device(device.device_id, SET_WIFI_UUID, &set_wifi_data)
                .await;
            if let Err(e) = res {
                tracing::error!("Failed to setup BT device: {:?}", e);
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AutoSetupSettings {
    pub ssid: String,
    pub psk: String,
    pub data: Option<ConnSettings>,
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct ConnSettings {
    pub mdns: bool,
    pub ws_url: Option<String>,
}

/// Fetched once per pass, before connecting to anything: without settings there is nothing to
/// write, and connecting anyway would only hold devices that accept a single connection.
async fn load_set_wifi_data() -> Option<Vec<u8>> {
    tracing::trace!("Getting wifi settings");
    let auto_setup_settings = match crate::socket::api::get_auto_setup_settings().await {
        Ok(ass) => ass,
        Err(api_err) => match std::env::var("AUTOSETUP_SETTINGS") {
            Ok(ass) => ass,
            Err(_) => {
                tracing::warn!(
                    "No wifi settings (API: {api_err:?}, AUTOSETUP_SETTINGS unset), skipping this pass"
                );
                return None;
            }
        },
    };

    set_wifi_data(&auto_setup_settings)
}

fn set_wifi_data(auto_setup_settings: &str) -> Option<Vec<u8>> {
    match serde_json::from_str::<AutoSetupSettings>(auto_setup_settings) {
        Ok(ass) if ass.ssid.is_empty() => {
            tracing::trace!("Wifi ssid empty, skipping this pass");
            None
        }
        Ok(_) => {
            tracing::trace!("Got wifi settings");
            Some(format!("{auto_setup_settings}\0").into_bytes())
        }
        Err(e) => {
            tracing::error!("Wifi auto setup settings parse error: {e:?}, skipping this pass");
            None
        }
    }
}

// Each step is bounded, so one unreachable device can't stall the queue behind it. The work
// takes at most 25s and the disconnect 5s, so a device costs at most 30s.
const IS_CONNECTED_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVER_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The BLE operations of one setup, apart so the sequence can be tested without hardware.
trait SetupDevice {
    async fn is_connected(&self) -> Result<bool>;
    async fn connect(&self) -> Result<()>;
    async fn discover_services(&self) -> Result<()>;
    async fn write_set_wifi(&self, data: &[u8]) -> Result<()>;
    async fn disconnect(&self) -> Result<()>;
}

impl SetupDevice for btleplug::platform::Peripheral {
    async fn is_connected(&self) -> Result<bool> {
        Ok(Peripheral::is_connected(self).await?)
    }

    async fn connect(&self) -> Result<()> {
        Ok(Peripheral::connect(self).await?)
    }

    async fn discover_services(&self) -> Result<()> {
        Ok(Peripheral::discover_services(self).await?)
    }

    async fn write_set_wifi(&self, data: &[u8]) -> Result<()> {
        let characteristics = self.characteristics();
        let set_wifi = characteristics
            .iter()
            .find(|c| c.uuid == SET_WIFI_UUID)
            .ok_or_else(|| anyhow::anyhow!("Couldn't find SET_WIFI characteristic!"))?;

        Ok(Peripheral::write(self, set_wifi, data, WriteType::WithoutResponse).await?)
    }

    async fn disconnect(&self) -> Result<()> {
        Ok(Peripheral::disconnect(self).await?)
    }
}

// The disconnect runs after every attempt, whatever its outcome: a device in setup mode accepts
// one connection, so one left open hides it until BlueZ or the connector restarts. It also
// cancels a `connect()` that timed out while still pending.
async fn setup_bt_device(
    device: &impl SetupDevice,
    local_name: &str,
    set_wifi_data: &[u8],
) -> Result<()> {
    let started = Instant::now();
    let res = write_set_wifi(device, local_name, set_wifi_data).await;

    let disconnect_started = Instant::now();
    match timeout(DISCONNECT_TIMEOUT, device.disconnect()).await {
        Ok(Ok(())) => tracing::trace!(
            "\"{local_name}\" disconnect: ok in {:?}",
            disconnect_started.elapsed()
        ),
        Ok(Err(e)) => tracing::warn!("\"{local_name}\" disconnect failed: {e:?}"),
        Err(_) => {
            tracing::warn!("\"{local_name}\" disconnect timed out after {DISCONNECT_TIMEOUT:?}")
        }
    }

    tracing::trace!("\"{local_name}\" setup took {:?}", started.elapsed());
    res
}

async fn write_set_wifi(
    device: &impl SetupDevice,
    local_name: &str,
    set_wifi_data: &[u8],
) -> Result<()> {
    let connected = step(
        local_name,
        "is_connected",
        IS_CONNECTED_TIMEOUT,
        device.is_connected(),
    )
    .await?;
    if !connected {
        step(local_name, "connect", CONNECT_TIMEOUT, device.connect()).await?;
    }

    step(
        local_name,
        "discover",
        DISCOVER_TIMEOUT,
        device.discover_services(),
    )
    .await?;

    // WithoutResponse: an ok here means the write was queued, not that the device got it
    tracing::trace!(
        "\"{local_name}\" writing {} bytes WithoutResponse",
        set_wifi_data.len()
    );
    step(
        local_name,
        "write",
        WRITE_TIMEOUT,
        device.write_set_wifi(set_wifi_data),
    )
    .await?;

    tracing::info!("Wrote wifi settings to device");
    Ok(())
}

async fn step<T>(
    local_name: &str,
    name: &str,
    limit: Duration,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let started = Instant::now();
    let res = timeout(limit, work).await;
    let elapsed = started.elapsed();

    match &res {
        Ok(Ok(_)) => tracing::trace!("\"{local_name}\" {name}: ok in {elapsed:?}"),
        Ok(Err(e)) => tracing::trace!("\"{local_name}\" {name}: failed in {elapsed:?}: {e:?}"),
        Err(_) => tracing::trace!("\"{local_name}\" {name}: timed out after {elapsed:?}"),
    }

    res.map_err(|_| anyhow::anyhow!("{name} timed out after {limit:?}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE_ID: u32 = 0x1A2B3C;
    const DEVICE_NAME: &str = "FKM-1A2B3C";

    #[test]
    fn parses_the_name_the_firmware_builds() {
        assert_eq!(
            parse_device_id(&format!("FKM-{DEVICE_ID:X}")),
            Some(DEVICE_ID)
        );
        // no zero padding in the firmware format
        assert_eq!(parse_device_id("FKM-1"), Some(1));
        // the largest id the firmware can produce
        assert_eq!(parse_device_id("FKM-7FFFFFFF"), Some(0x7FFF_FFFF));
    }

    #[test]
    fn skips_a_device_bluez_did_not_hear_in_this_scan() {
        assert!(heard_in_this_scan(DEVICE_NAME, Some(-60)));
        assert!(heard_in_this_scan(DEVICE_NAME, Some(0)));
        // cached from an earlier scan: it left setup mode, a connect would only time out
        assert!(!heard_in_this_scan(DEVICE_NAME, None));
    }

    #[test]
    fn hex_digits_match_in_either_case() {
        assert_eq!(parse_device_id("FKM-1a2b3c"), Some(DEVICE_ID));
    }

    #[test]
    fn rejects_names_that_are_not_a_device_id() {
        for name in [
            "",
            "FKM-",
            "FKM",
            "fkm-1A2B3C",
            "FKM-XYZ",
            "FKM-+1A2B3C",
            "FKM--1",
            "FKM- 1A2B3C",
            "FKM-1A2B3C ",
            "FKM-100000000",
            "Other-1A2B3C",
        ] {
            assert_eq!(parse_device_id(name), None, "{name:?}");
        }
    }

    #[tokio::test]
    async fn connected_device_is_skipped() {
        let state = SharedAppState::new(false).await;
        let _connected = state.connected_devices.track(DEVICE_ID, None);

        assert!(!should_setup_device(&state, DEVICE_NAME));
    }

    #[tokio::test]
    async fn device_without_a_connection_is_tried() {
        let state = SharedAppState::new(false).await;
        let _connected = state.connected_devices.track(DEVICE_ID + 1, None);

        assert!(should_setup_device(&state, DEVICE_NAME));
    }

    #[tokio::test]
    async fn fkm_name_that_does_not_parse_is_tried() {
        let state = SharedAppState::new(false).await;

        assert!(should_setup_device(&state, "FKM-"));
        assert!(should_setup_device(&state, "FKM-XYZ"));
        assert!(should_setup_device(&state, "FKM-100000000"));
    }

    #[tokio::test]
    async fn other_devices_are_not_set_up() {
        let state = SharedAppState::new(false).await;

        assert!(!should_setup_device(&state, ""));
        assert!(!should_setup_device(&state, "Headphones"));
    }

    #[tokio::test]
    async fn device_is_tried_again_on_every_pass() {
        let state = SharedAppState::new(false).await;

        // a write that never led to a connection, like a wrong wifi password
        assert!(should_setup_device(&state, DEVICE_NAME));
        assert!(should_setup_device(&state, DEVICE_NAME));
    }

    #[tokio::test]
    async fn device_that_went_offline_is_tried_again() {
        let state = SharedAppState::new(false).await;

        let connected = state.connected_devices.track(DEVICE_ID, None);
        assert!(!should_setup_device(&state, DEVICE_NAME));

        drop(connected);
        assert!(should_setup_device(&state, DEVICE_NAME));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Lookup {
        Found,
        Empty,
        Fail,
        Hang,
    }

    /// Answers lookups from a script, then keeps repeating the last answer
    struct FakeBluetooth {
        lookups: std::collections::VecDeque<Lookup>,
        pass_fails: bool,
        calls: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl FakeBluetooth {
        fn new(lookups: impl IntoIterator<Item = Lookup>) -> Self {
            Self {
                lookups: lookups.into_iter().collect(),
                pass_fails: false,
                calls: Default::default(),
            }
        }
    }

    impl Bluetooth for FakeBluetooth {
        async fn find_adapter(&mut self) -> Result<bool> {
            self.calls.lock().unwrap().push("find");
            let lookup = if self.lookups.len() > 1 {
                self.lookups.pop_front().unwrap()
            } else {
                self.lookups[0]
            };
            match lookup {
                Lookup::Found => Ok(true),
                Lookup::Empty => Ok(false),
                Lookup::Fail => Err(anyhow::anyhow!("lookup failed")),
                Lookup::Hang => std::future::pending().await,
            }
        }

        async fn setup_pass(&mut self, _state: &SharedAppState) -> Result<()> {
            self.calls.lock().unwrap().push("pass");
            if self.pass_fails {
                return Err(anyhow::anyhow!("scan failed"));
            }
            Ok(())
        }

        fn reset(&mut self) {
            self.calls.lock().unwrap().push("reset");
        }
    }

    /// Runs the task for its checks at 0 s, 5 s, … before `duration`, and returns what it called
    async fn run_task(
        state: &SharedAppState,
        fake: FakeBluetooth,
        duration: Duration,
    ) -> Vec<&'static str> {
        let calls = fake.calls.clone();
        assert!(
            timeout(duration, bluetooth_task(state, fake))
                .await
                .is_err()
        );
        calls.lock().unwrap().clone()
    }

    fn bluetooth_state(state: &SharedAppState) -> Option<BluetoothState> {
        *state.watch_bluetooth().borrow()
    }

    #[tokio::test(start_paused = true)]
    async fn state_follows_the_adapter_lookup() {
        use BluetoothState::{NoAdapter, Ok};

        let state = SharedAppState::new(false).await;
        let mut fake = FakeBluetooth::new([
            Lookup::Found,
            Lookup::Fail,
            Lookup::Found,
            Lookup::Empty,
            Lookup::Found,
            Lookup::Hang,
            Lookup::Found,
        ]);
        assert_eq!(bluetooth_state(&state), None);

        for expected in [Ok, NoAdapter, Ok, NoAdapter, Ok, NoAdapter, Ok] {
            assert_eq!(check_adapter(&state, &mut fake).await, expected);
            assert_eq!(bluetooth_state(&state), Some(expected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn adapter_is_checked_every_5_seconds_with_auto_setup_off() {
        let state = SharedAppState::new(false).await;
        let fake = FakeBluetooth::new([Lookup::Found, Lookup::Found, Lookup::Empty]);

        let calls = run_task(&state, fake, Duration::from_secs(11)).await;

        assert_eq!(calls, ["find", "find", "find"]);
        assert_eq!(bluetooth_state(&state), Some(BluetoothState::NoAdapter));
    }

    #[tokio::test(start_paused = true)]
    async fn task_keeps_retrying_until_there_is_an_adapter_and_then_sets_up() {
        let state = SharedAppState::new(false).await;
        state.inner.write().await.auto_setup = true;
        let fake = FakeBluetooth::new([Lookup::Fail, Lookup::Empty, Lookup::Found]);

        let calls = run_task(&state, fake, Duration::from_secs(11)).await;

        // an empty list is an answer, so only the failed lookup starts a new session
        assert_eq!(calls, ["find", "reset", "find", "find", "pass"]);
        assert_eq!(bluetooth_state(&state), Some(BluetoothState::Ok));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_pass_with_an_adapter_stays_ok_and_is_retried() {
        let state = SharedAppState::new(false).await;
        state.inner.write().await.auto_setup = true;
        let mut changes = state.watch_bluetooth();
        let mut fake = FakeBluetooth::new([Lookup::Found]);
        fake.pass_fails = true;

        let calls = run_task(&state, fake, Duration::from_secs(6)).await;

        assert_eq!(calls, ["find", "pass", "reset", "find", "pass", "reset"]);
        assert_eq!(*changes.borrow_and_update(), Some(BluetoothState::Ok));
    }

    #[tokio::test]
    async fn bluetooth_session_can_be_dropped_in_async_code() {
        drop(SessionRuntime::new().unwrap());
    }

    #[derive(Clone, Copy)]
    enum Step {
        Ok,
        Fail,
        Hang,
        Take(Duration),
    }

    impl Step {
        async fn run(self) -> Result<()> {
            match self {
                Step::Ok => Ok(()),
                Step::Fail => Err(anyhow::anyhow!("step failed")),
                Step::Hang => std::future::pending().await,
                Step::Take(duration) => {
                    tokio::time::sleep(duration).await;
                    Ok(())
                }
            }
        }
    }

    struct FakeDevice {
        connected: bool,
        connect: Step,
        discover: Step,
        write: Step,
        disconnect: Step,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    impl FakeDevice {
        fn new() -> Self {
            Self {
                connected: false,
                connect: Step::Ok,
                discover: Step::Ok,
                write: Step::Ok,
                disconnect: Step::Ok,
                calls: Default::default(),
            }
        }

        fn record(&self, call: &'static str) {
            self.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl SetupDevice for FakeDevice {
        async fn is_connected(&self) -> Result<bool> {
            self.record("is_connected");
            Ok(self.connected)
        }

        async fn connect(&self) -> Result<()> {
            self.record("connect");
            self.connect.run().await
        }

        async fn discover_services(&self) -> Result<()> {
            self.record("discover");
            self.discover.run().await
        }

        async fn write_set_wifi(&self, _data: &[u8]) -> Result<()> {
            self.record("write");
            self.write.run().await
        }

        async fn disconnect(&self) -> Result<()> {
            self.record("disconnect");
            self.disconnect.run().await
        }
    }

    async fn setup(device: &FakeDevice) -> Result<()> {
        setup_bt_device(device, DEVICE_NAME, b"{}\0").await
    }

    #[tokio::test(start_paused = true)]
    async fn successful_setup_disconnects() {
        let device = FakeDevice::new();

        assert!(setup(&device).await.is_ok());
        assert_eq!(
            device.calls(),
            ["is_connected", "connect", "discover", "write", "disconnect"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn device_already_connected_is_not_connected_again_but_is_disconnected() {
        let device = FakeDevice {
            connected: true,
            ..FakeDevice::new()
        };

        assert!(setup(&device).await.is_ok());
        assert_eq!(
            device.calls(),
            ["is_connected", "discover", "write", "disconnect"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_step_still_disconnects() {
        for (device, last_step) in [
            (
                FakeDevice {
                    connect: Step::Fail,
                    ..FakeDevice::new()
                },
                "connect",
            ),
            (
                FakeDevice {
                    discover: Step::Fail,
                    ..FakeDevice::new()
                },
                "discover",
            ),
            // also how a missing SET_WIFI characteristic fails
            (
                FakeDevice {
                    write: Step::Fail,
                    ..FakeDevice::new()
                },
                "write",
            ),
        ] {
            let res = setup(&device).await;

            assert_eq!(res.unwrap_err().to_string(), "step failed", "{last_step}");
            let calls = device.calls();
            assert_eq!(calls[calls.len() - 2..], [last_step, "disconnect"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_step_times_out_and_still_disconnects() {
        for (device, last_step, limit) in [
            (
                FakeDevice {
                    connect: Step::Hang,
                    ..FakeDevice::new()
                },
                "connect",
                CONNECT_TIMEOUT,
            ),
            (
                FakeDevice {
                    discover: Step::Hang,
                    ..FakeDevice::new()
                },
                "discover",
                DISCOVER_TIMEOUT,
            ),
            (
                FakeDevice {
                    write: Step::Hang,
                    ..FakeDevice::new()
                },
                "write",
                WRITE_TIMEOUT,
            ),
        ] {
            let start = Instant::now();
            let res = setup(&device).await;

            assert_eq!(
                res.unwrap_err().to_string(),
                format!("{last_step} timed out after {limit:?}")
            );
            assert_eq!(start.elapsed(), limit);
            let calls = device.calls();
            assert_eq!(calls[calls.len() - 2..], [last_step, "disconnect"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_disconnect_is_bounded_and_keeps_setup_result() {
        let device = FakeDevice {
            disconnect: Step::Hang,
            ..FakeDevice::new()
        };
        let start = Instant::now();

        assert!(setup(&device).await.is_ok());
        assert_eq!(start.elapsed(), DISCONNECT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn slowest_setup_stays_within_30_seconds() {
        let just_under = |limit: Duration| Step::Take(limit - Duration::from_millis(1));
        let device = FakeDevice {
            connect: just_under(CONNECT_TIMEOUT),
            discover: just_under(DISCOVER_TIMEOUT),
            write: just_under(WRITE_TIMEOUT),
            disconnect: Step::Hang,
            ..FakeDevice::new()
        };
        let start = Instant::now();

        assert!(setup(&device).await.is_ok());
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(
            IS_CONNECTED_TIMEOUT
                + CONNECT_TIMEOUT
                + DISCOVER_TIMEOUT
                + WRITE_TIMEOUT
                + DISCONNECT_TIMEOUT,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn settings_are_written_nul_terminated() {
        let settings = r#"{"ssid":"example-net","psk":"example-psk","data":null}"#;

        assert_eq!(
            set_wifi_data(settings),
            Some(format!("{settings}\0").into_bytes())
        );
    }

    #[test]
    fn settings_without_an_ssid_are_not_written() {
        assert_eq!(set_wifi_data(r#"{"ssid":"","psk":"example-psk"}"#), None);
    }

    #[test]
    fn settings_that_do_not_parse_are_not_written() {
        assert_eq!(set_wifi_data(""), None);
        assert_eq!(set_wifi_data(r#"{"psk":"example-psk"}"#), None);
    }
}
