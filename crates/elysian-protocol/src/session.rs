//! Persistent `MqttSession` actor: LAN-priority routing with defer-close + 6s cloud failback,
//! incremental `msg:1` diff merging, live `MachineState` watch/broadcast channels, and automatic
//! once-per-session `app_cert_install` (with `84033545` retry on printer reboot).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use elysian_device::{AmsState, MachineState, ModuleVersionInfo};
use rumqttc::{AsyncClient, Event, Incoming, QoS};
use serde_json::{Map, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::cloud::{cloud_mqtt_host, cloud_mqtt_user, CloudSession};
use crate::credentials::{
    default_config_dir, load_device_cert, save_device_cert, SlicerCredentials,
};
use crate::lan_mqtt::{
    extract_command_name, extract_sequence_id, is_command_reply, merge_push_status_json,
    mqtt_options, report_needs_cert_install, report_rejected, tls_config_for_broker, BrokerAuth,
    MqttSessionError,
};
use crate::mqtt::{
    app_cert_install, get_version, next_sequence_id, parse_ams, parse_module_versions,
    parse_ota_version, parse_printer_cert, parse_push_status, pushall, report_topic, request_topic,
    LAN_MQTT_PORT, LAN_MQTT_USER,
};
use crate::signing::{maybe_sign_ex, would_sign};
use crate::ssdp::{lan_ip_from_push_status, DiscoveredPrinter, SsdpRegistry};

/// Default LAN silence threshold before failing back to cloud reports (matches OBN `kLanSilenceFailback`).
pub const DEFAULT_LAN_SILENCE_FAILBACK: Duration = Duration::from_secs(6);
/// Default watchdog tick interval (matches OBN `kLanWatchdogTick`).
pub const DEFAULT_LAN_WATCHDOG_TICK: Duration = Duration::from_secs(2);

/// Active report subscription mode in the LAN-priority defer-close FSM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportMode {
    CloudSubscribed,
    LanPreferred,
}

/// Action emitted by [`LanPriorityFsm`] for the session actor to execute on the cloud MQTT leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailbackAction {
    None,
    /// Defer-close cloud reports (unsubscribe `device/<serial>/report`; socket stays open).
    UnsubscribeCloudReports,
    /// Failback to cloud reports (re-subscribe `device/<serial>/report`).
    SubscribeCloudReports,
}

/// Pure, unit-testable FSM reproducing OBN's LAN-priority defer-close + failback policy
/// (`STATUS.md` §8.3).
#[derive(Debug, Clone)]
pub struct LanPriorityFsm {
    mode: TransportMode,
    last_lan_report: Option<Instant>,
    silence_failback: Duration,
}

impl LanPriorityFsm {
    pub fn new(silence_failback: Duration) -> Self {
        Self {
            mode: TransportMode::CloudSubscribed,
            last_lan_report: None,
            silence_failback,
        }
    }

    pub fn mode(&self) -> TransportMode {
        self.mode
    }

    pub fn last_lan_report(&self) -> Option<Instant> {
        self.last_lan_report
    }

    /// Record a LAN report arriving at `now`. On first transition from `CloudSubscribed`
    /// to `LanPreferred`, asks the actor to defer-close (unsubscribe) cloud reports.
    pub fn on_lan_report(&mut self, now: Instant) -> FailbackAction {
        self.last_lan_report = Some(now);
        if self.mode == TransportMode::CloudSubscribed {
            self.mode = TransportMode::LanPreferred;
            FailbackAction::UnsubscribeCloudReports
        } else {
            FailbackAction::None
        }
    }

    /// Periodic watchdog check: if LAN has been silent longer than `silence_failback`,
    /// fail back to `CloudSubscribed`.
    pub fn on_watchdog_tick(&mut self, now: Instant) -> FailbackAction {
        if self.mode != TransportMode::LanPreferred {
            return FailbackAction::None;
        }
        let silent = self
            .last_lan_report
            .map(|t| now.saturating_duration_since(t) >= self.silence_failback)
            .unwrap_or(true);
        if silent {
            self.mode = TransportMode::CloudSubscribed;
            FailbackAction::SubscribeCloudReports
        } else {
            FailbackAction::None
        }
    }

    /// Immediate failback when the LAN MQTT transport drops or errors.
    pub fn on_lan_disconnect(&mut self) -> FailbackAction {
        if self.mode == TransportMode::LanPreferred {
            self.mode = TransportMode::CloudSubscribed;
            FailbackAction::SubscribeCloudReports
        } else {
            FailbackAction::None
        }
    }

    /// True if cloud report subscription should be suppressed (reconciles implicit subscribes).
    pub fn should_suppress_cloud_report_subscribe(&self) -> bool {
        self.mode == TransportMode::LanPreferred
    }
}

/// Live state snapshot published by [`MqttSession`] on every status/transport update.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub serial: String,
    pub machine: MachineState,
    pub ams: AmsState,
    pub transport: TransportMode,
    pub lan_connected: bool,
    pub cloud_connected: bool,
    pub lan_ip: Option<String>,
    pub app_cert_installed_lan: bool,
    pub app_cert_installed_cloud: bool,
}

impl SessionSnapshot {
    fn new(serial: String, lan_ip: Option<String>) -> Self {
        let machine = MachineState {
            serial: serial.clone(),
            ..MachineState::default()
        };
        Self {
            serial,
            machine,
            ams: AmsState::default(),
            transport: TransportMode::CloudSubscribed,
            lan_connected: false,
            cloud_connected: false,
            lan_ip,
            app_cert_installed_lan: false,
            app_cert_installed_cloud: false,
        }
    }
}

/// Discrete event stream broadcast to UI / CLI subscribers.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum SessionEvent {
    SnapshotUpdated(SessionSnapshot),
    ReportReceived {
        from_lan: bool,
        payload: String,
    },
    TransportChanged(TransportMode),
    ConnectionChanged {
        lan_connected: bool,
        cloud_connected: bool,
    },
    Error(String),
}

/// Configuration for spawning a persistent [`MqttSession`].
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub serial: String,
    pub lan_host: Option<String>,
    pub lan_access_code: Option<String>,
    pub cloud: Option<CloudSession>,
    pub credentials: SlicerCredentials,
    pub config_dir: PathBuf,
    pub ssdp_registry: Option<SsdpRegistry>,
    pub lan_silence_failback: Duration,
    pub lan_watchdog_tick: Duration,
}

impl SessionConfig {
    pub fn new(serial: impl Into<String>) -> Self {
        Self {
            serial: serial.into(),
            lan_host: None,
            lan_access_code: None,
            cloud: None,
            credentials: SlicerCredentials::default(),
            config_dir: default_config_dir(),
            ssdp_registry: None,
            lan_silence_failback: DEFAULT_LAN_SILENCE_FAILBACK,
            lan_watchdog_tick: DEFAULT_LAN_WATCHDOG_TICK,
        }
    }
}

enum ActorCmd {
    Publish {
        payload: String,
        wait_report: Duration,
        reply: oneshot::Sender<Result<Option<String>, MqttSessionError>>,
    },
    PushAll,
    GetVersion,
    Shutdown,
}

enum TransportMsg {
    Connected { from_lan: bool },
    Disconnected { from_lan: bool, reason: String },
    Report { from_lan: bool, payload: String },
}

struct PendingReply {
    sent_seq: Option<String>,
    sent_cmd: Option<String>,
    tx: oneshot::Sender<String>,
}

/// Handle to a running persistent [`MqttSession`] actor.
#[derive(Clone)]
pub struct MqttSession {
    cmd_tx: mpsc::Sender<ActorCmd>,
    snapshot_rx: watch::Receiver<SessionSnapshot>,
    event_tx: broadcast::Sender<SessionEvent>,
}

impl MqttSession {
    /// Spawn a persistent MQTT session actor on the current Tokio runtime.
    pub fn spawn(cfg: SessionConfig) -> Self {
        let initial = SessionSnapshot::new(cfg.serial.clone(), cfg.lan_host.clone());
        let (snapshot_tx, snapshot_rx) = watch::channel(initial.clone());
        let (event_tx, _) = broadcast::channel(128);
        let (cmd_tx, cmd_rx) = mpsc::channel(32);

        let event_tx_actor = event_tx.clone();
        tokio::spawn(run_session_actor(
            cfg,
            initial,
            snapshot_tx,
            event_tx_actor,
            cmd_rx,
        ));

        Self {
            cmd_tx,
            snapshot_rx,
            event_tx,
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn subscribe_snapshots(&self) -> watch::Receiver<SessionSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    /// True if either the LAN or Cloud MQTT leg has completed `ConnAck`.
    pub fn is_connected(&self) -> bool {
        let snap = self.snapshot_rx.borrow();
        snap.lan_connected || snap.cloud_connected
    }

    /// Wait until either the LAN or Cloud MQTT leg completes `ConnAck` (or `timeout` expires).
    ///
    /// Replaces ad-hoc sleeps before one-shot `publish()` calls (e.g. calibration/control commands).
    pub async fn wait_connected(&self, timeout: Duration) -> Result<(), MqttSessionError> {
        if self.is_connected() {
            return Ok(());
        }
        let mut rx = self.snapshot_rx.clone();
        let wait = async {
            loop {
                if rx.changed().await.is_err() {
                    return Err(MqttSessionError::Message(
                        "session closed before ConnAck".into(),
                    ));
                }
                let snap = rx.borrow();
                if snap.lan_connected || snap.cloud_connected {
                    return Ok(());
                }
            }
        };
        tokio::time::timeout(timeout, wait).await.map_err(|_| {
            MqttSessionError::Message(format!("MQTT ConnAck timed out after {timeout:?}"))
        })?
    }

    pub async fn request_pushall(&self) -> Result<(), MqttSessionError> {
        self.cmd_tx
            .send(ActorCmd::PushAll)
            .await
            .map_err(|_| MqttSessionError::Message("session closed".into()))
    }

    pub async fn request_version(&self) -> Result<(), MqttSessionError> {
        self.cmd_tx
            .send(ActorCmd::GetVersion)
            .await
            .map_err(|_| MqttSessionError::Message("session closed".into()))
    }

    /// Publish an MQTT JSON command (LAN-first, cloud fallback), automatically ensuring
    /// `app_cert_install` has run once on the active transport, signing privileged frames,
    /// and retrying once on `84033545` if the printer rebooted.
    pub async fn publish(
        &self,
        payload: impl Into<String>,
        wait_report: Duration,
    ) -> Result<Option<String>, MqttSessionError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCmd::Publish {
                payload: payload.into(),
                wait_report,
                reply: reply_tx,
            })
            .await
            .map_err(|_| MqttSessionError::Message("session closed".into()))?;
        reply_rx
            .await
            .map_err(|_| MqttSessionError::Message("session actor dropped reply".into()))?
    }

    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(ActorCmd::Shutdown).await;
    }
}

async fn run_session_actor(
    cfg: SessionConfig,
    mut snap: SessionSnapshot,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    event_tx: broadcast::Sender<SessionEvent>,
    mut cmd_rx: mpsc::Receiver<ActorCmd>,
) {
    let (tx_ev, mut rx_ev) = mpsc::channel::<TransportMsg>(128);
    let mut lan_client: Option<AsyncClient> = None;
    let mut cloud_client: Option<AsyncClient> = None;
    let mut lan_task = None;
    let mut cloud_task = None;

    // Start LAN MQTT leg if IP + access code are configured.
    if let (Some(host), Some(code)) = (
        cfg.lan_host.as_deref().filter(|s| !s.is_empty()),
        cfg.lan_access_code.as_deref().filter(|s| !s.is_empty()),
    ) {
        let auth = BrokerAuth {
            host,
            port: LAN_MQTT_PORT,
            user: LAN_MQTT_USER.to_string(),
            password: code,
            serial: &cfg.serial,
        };
        match tls_config_for_broker(&auth, None).and_then(|tls| mqtt_options(&auth, tls)) {
            Ok(opts) => {
                let (client, eventloop) = AsyncClient::new(opts, 64);
                lan_client = Some(client.clone());
                let serial = cfg.serial.clone();
                let tx = tx_ev.clone();
                lan_task = Some(tokio::spawn(drive_mqtt_leg(
                    client, eventloop, serial, true, tx,
                )));
            }
            Err(err) => {
                let _ = event_tx.send(SessionEvent::Error(format!("LAN MQTT init: {err}")));
            }
        }
    }

    // Start Cloud MQTT leg if session is ready.
    if let Some(cloud) = cfg.cloud.as_ref().filter(|c| c.is_ready()) {
        let serial = if cfg.serial.is_empty() {
            cloud.serial.as_str()
        } else {
            cfg.serial.as_str()
        };
        let auth = BrokerAuth {
            host: cloud_mqtt_host(&cloud.region),
            port: LAN_MQTT_PORT,
            user: cloud_mqtt_user(&cloud.user_id),
            password: cloud.access_token.as_str(),
            serial,
        };
        match tls_config_for_broker(&auth, None).and_then(|tls| mqtt_options(&auth, tls)) {
            Ok(opts) => {
                let (client, eventloop) = AsyncClient::new(opts, 64);
                cloud_client = Some(client.clone());
                let serial = serial.to_string();
                let tx = tx_ev.clone();
                cloud_task = Some(tokio::spawn(drive_mqtt_leg(
                    client, eventloop, serial, false, tx,
                )));
            }
            Err(err) => {
                let _ = event_tx.send(SessionEvent::Error(format!("Cloud MQTT init: {err}")));
            }
        }
    }

    let mut fsm = LanPriorityFsm::new(cfg.lan_silence_failback);
    let mut merged_print = Map::new();
    let mut ota_version = String::new();
    let mut module_versions: Vec<ModuleVersionInfo> = Vec::new();
    let mut pending_replies: Vec<PendingReply> = Vec::new();
    let mut watchdog = tokio::time::interval(cfg.lan_watchdog_tick);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                if cloud_client.is_some() {
                    if let FailbackAction::SubscribeCloudReports = fsm.on_watchdog_tick(Instant::now()) {
                        snap.transport = fsm.mode();
                        if let Some(cc) = &cloud_client {
                            let _ = cc.subscribe(report_topic(&cfg.serial), QoS::AtMostOnce).await;
                        }
                        let _ = snapshot_tx.send(snap.clone());
                        let _ = event_tx.send(SessionEvent::TransportChanged(snap.transport));
                    }
                }
            }
            Some(ev) = rx_ev.recv() => {
                match ev {
                    TransportMsg::Connected { from_lan } => {
                        if from_lan {
                            snap.lan_connected = true;
                            if let Some(lc) = &lan_client {
                                let _ = lc.subscribe(report_topic(&cfg.serial), QoS::AtMostOnce).await;
                                let _ = lc.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, pushall(next_sequence_id())).await;
                                let _ = lc.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, get_version(next_sequence_id())).await;
                            }
                        } else {
                            snap.cloud_connected = true;
                            if let Some(cc) = &cloud_client {
                                if !fsm.should_suppress_cloud_report_subscribe() {
                                    let _ = cc.subscribe(report_topic(&cfg.serial), QoS::AtMostOnce).await;
                                    let _ = cc.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, pushall(next_sequence_id())).await;
                                    let _ = cc.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, get_version(next_sequence_id())).await;
                                }
                            }
                        }
                        let _ = snapshot_tx.send(snap.clone());
                        let _ = event_tx.send(SessionEvent::ConnectionChanged {
                            lan_connected: snap.lan_connected,
                            cloud_connected: snap.cloud_connected,
                        });
                    }
                    TransportMsg::Disconnected { from_lan, reason } => {
                        if from_lan {
                            snap.lan_connected = false;
                            if cloud_client.is_some() {
                                if let FailbackAction::SubscribeCloudReports = fsm.on_lan_disconnect() {
                                    snap.transport = fsm.mode();
                                    if let Some(cc) = &cloud_client {
                                        let _ = cc.subscribe(report_topic(&cfg.serial), QoS::AtMostOnce).await;
                                    }
                                    let _ = event_tx.send(SessionEvent::TransportChanged(snap.transport));
                                }
                            }
                        } else {
                            snap.cloud_connected = false;
                        }
                        let _ = snapshot_tx.send(snap.clone());
                        let _ = event_tx.send(SessionEvent::ConnectionChanged {
                            lan_connected: snap.lan_connected,
                            cloud_connected: snap.cloud_connected,
                        });
                        let _ = event_tx.send(SessionEvent::Error(reason));
                    }
                    TransportMsg::Report { from_lan, payload } => {
                        // Harvest printer_cert if this is an app_cert_install reply.
                        if let Some(pem) = parse_printer_cert(&payload) {
                            if !cfg.serial.is_empty() {
                                let _ = save_device_cert(&cfg.config_dir, &cfg.serial, &pem);
                            }
                        }

                        // Deliver to any waiting publish reply handler first.
                        if !pending_replies.is_empty() {
                            let mut idx = 0;
                            while idx < pending_replies.len() {
                                let matches = is_command_reply(
                                    &payload,
                                    pending_replies[idx].sent_seq.as_deref(),
                                    pending_replies[idx].sent_cmd.as_deref(),
                                );
                                if matches {
                                    let waiter = pending_replies.remove(idx);
                                    let _ = waiter.tx.send(payload.clone());
                                } else {
                                    idx += 1;
                                }
                            }
                        }

                        let _ = event_tx.send(SessionEvent::ReportReceived {
                            from_lan,
                            payload: payload.clone(),
                        });

                        // Update LAN-priority FSM when LAN reports arrive.
                        if from_lan {
                            if let FailbackAction::UnsubscribeCloudReports =
                                fsm.on_lan_report(Instant::now())
                            {
                                snap.transport = fsm.mode();
                                if let Some(cc) = &cloud_client {
                                    let _ = cc.unsubscribe(report_topic(&cfg.serial)).await;
                                }
                                let _ = event_tx.send(SessionEvent::TransportChanged(snap.transport));
                            } else if snap.transport != TransportMode::LanPreferred {
                                snap.transport = TransportMode::LanPreferred;
                                let _ = event_tx.send(SessionEvent::TransportChanged(snap.transport));
                            }
                        }

                        // Harvest LAN IP from cloud/LAN push_status into SSDP registry.
                        if let Some(ip) = lan_ip_from_push_status(&payload) {
                            if snap.lan_ip.as_deref() != Some(ip.as_str()) {
                                snap.lan_ip = Some(ip.clone());
                                if let Some(reg) = &cfg.ssdp_registry {
                                    if let Some(mut existing) = reg.lookup_by_serial(&cfg.serial) {
                                        existing.dev_ip = ip;
                                        reg.upsert(existing);
                                    } else {
                                        reg.upsert(DiscoveredPrinter {
                                            dev_id: cfg.serial.clone(),
                                            dev_ip: ip,
                                            ..DiscoveredPrinter::default()
                                        });
                                    }
                                }
                            }
                        }

                        let mut changed = false;
                        if let Some(mods) = parse_module_versions(&payload) {
                            if let Some(ota) = mods.iter().find(|m| m.name == "ota") {
                                if !ota.sw_ver.is_empty() {
                                    ota_version = ota.sw_ver.clone();
                                    snap.machine.ota_version = ota_version.clone();
                                }
                                if snap.machine.name.is_empty() && !ota.product_name.is_empty() {
                                    snap.machine.name = ota.product_name.clone();
                                }
                            }
                            module_versions = mods;
                            snap.machine.module_versions = module_versions.clone();
                            backfill_ams_sns(&mut snap.ams, &module_versions);
                            changed = true;
                        } else if let Some(ver) = parse_ota_version(&payload) {
                            ota_version = ver;
                            snap.machine.ota_version = ota_version.clone();
                            changed = true;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(&payload) {
                            if merge_push_status_json(&mut merged_print, &v).is_some() {
                                let wrapped = serde_json::json!({ "print": Value::Object(merged_print.clone()) }).to_string();
                                if let Some(mut st) = parse_push_status(&wrapped) {
                                    if st.serial.is_empty() {
                                        st.serial = cfg.serial.clone();
                                    }
                                    if st.name.is_empty() && !snap.machine.name.is_empty() {
                                        st.name = snap.machine.name.clone();
                                    }
                                    st.online = true;
                                    if !ota_version.is_empty() {
                                        st.ota_version = ota_version.clone();
                                    }
                                    if !module_versions.is_empty() {
                                        st.module_versions = module_versions.clone();
                                    }
                                    snap.machine = st;
                                    changed = true;
                                }
                                if let Some(mut ams) = parse_ams(&wrapped) {
                                    backfill_ams_sns(&mut ams, &module_versions);
                                    snap.ams = ams;
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            let _ = snapshot_tx.send(snap.clone());
                            let _ = event_tx.send(SessionEvent::SnapshotUpdated(snap.clone()));
                        }
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    ActorCmd::PushAll => {
                        let body = pushall(next_sequence_id());
                        if let Some(client) = active_client(snap.lan_connected, &lan_client, &cloud_client) {
                            let _ = client.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, body).await;
                        }
                    }
                    ActorCmd::GetVersion => {
                        let body = get_version(next_sequence_id());
                        if let Some(client) = active_client(snap.lan_connected, &lan_client, &cloud_client) {
                            let _ = client.publish(request_topic(&cfg.serial), QoS::AtMostOnce, false, body).await;
                        }
                    }
                    ActorCmd::Publish { payload, wait_report, reply } => {
                        let use_lan = snap.lan_connected && lan_client.is_some();
                        let target = if use_lan {
                            lan_client.clone()
                        } else {
                            cloud_client.clone()
                        };
                        let Some(client) = target else {
                            let _ = reply.send(Err(MqttSessionError::Message("no connected MQTT transport".into())));
                            continue;
                        };
                        let secured = !snap.machine.developer_mode || (snap.machine.fun == 0 && cfg.credentials.can_sign());
                        let needs_sign = would_sign(&payload, &cfg.credentials);
                        let cert_installed = if use_lan {
                            &mut snap.app_cert_installed_lan
                        } else {
                            &mut snap.app_cert_installed_cloud
                        };
                        // Ensure once-per-session app_cert_install before privileged commands.
                        if secured && needs_sign && !*cert_installed && cfg.credentials.can_install_app_cert() {
                            if let Ok(Some(ack)) = send_and_wait_inline(
                                &client,
                                &cfg.serial,
                                app_cert_install(
                                    next_sequence_id(),
                                    cfg.credentials.cert_pem.as_deref().unwrap_or(""),
                                    cfg.credentials.crl_pem.as_deref().unwrap_or(""),
                                ),
                                Duration::from_secs(6),
                                &mut rx_ev,
                                &mut pending_replies,
                                &cfg.config_dir,
                            ).await {
                                if !report_rejected(&ack) {
                                    *cert_installed = true;
                                }
                            }
                        }

                        let device_cert = load_device_cert(&cfg.config_dir, &cfg.serial).ok().flatten();
                        let signed = match maybe_sign_ex(&payload, &cfg.credentials, device_cert.as_deref(), secured) {
                            Ok(s) => s,
                            Err(err) => {
                                let _ = reply.send(Err(err.into()));
                                continue;
                            }
                        };

                        let mut res = send_and_wait_inline(
                            &client,
                            &cfg.serial,
                            signed,
                            wait_report,
                            &mut rx_ev,
                            &mut pending_replies,
                            &cfg.config_dir,
                        ).await;

                        // Retry once on 84033545 (printer reboot cleared RAM app cert store).
                        if let Ok(Some(ref body)) = res {
                            if secured && needs_sign && report_needs_cert_install(body) && cfg.credentials.can_install_app_cert() {
                                *cert_installed = false;
                                if let Ok(Some(ack)) = send_and_wait_inline(
                                    &client,
                                    &cfg.serial,
                                    app_cert_install(
                                        next_sequence_id(),
                                        cfg.credentials.cert_pem.as_deref().unwrap_or(""),
                                        cfg.credentials.crl_pem.as_deref().unwrap_or(""),
                                    ),
                                    Duration::from_secs(6),
                                    &mut rx_ev,
                                    &mut pending_replies,
                                    &cfg.config_dir,
                                ).await {
                                    if !report_rejected(&ack) {
                                        *cert_installed = true;
                                    }
                                }
                                let fresh_cert = load_device_cert(&cfg.config_dir, &cfg.serial).ok().flatten();
                                let bumped = bump_sequence_id(&payload);
                                if let Ok(resigned) = maybe_sign_ex(&bumped, &cfg.credentials, fresh_cert.as_deref(), secured) {
                                    res = send_and_wait_inline(
                                        &client,
                                        &cfg.serial,
                                        resigned,
                                        wait_report,
                                        &mut rx_ev,
                                        &mut pending_replies,
                                        &cfg.config_dir,
                                    ).await;
                                }
                            }
                        }
                        let _ = snapshot_tx.send(snap.clone());
                        let _ = reply.send(res);
                    }
                    ActorCmd::Shutdown => break,
                }
            }
            else => break,
        }
    }

    if let Some(lc) = lan_client {
        let _ = lc.disconnect().await;
    }
    if let Some(cc) = cloud_client {
        let _ = cc.disconnect().await;
    }
    if let Some(t) = lan_task {
        t.abort();
    }
    if let Some(t) = cloud_task {
        t.abort();
    }
}

fn backfill_ams_sns(ams: &mut AmsState, modules: &[ModuleVersionInfo]) {
    if modules.is_empty() || ams.units.is_empty() {
        return;
    }
    for unit in &mut ams.units {
        if !unit.ams_sn.is_empty() {
            continue;
        }
        let n3f = format!("n3f/{}", unit.id);
        let ams_key = format!("ams/{}", unit.id);
        let n3s = format!("n3s/{}", unit.id);
        if let Some(m) = modules
            .iter()
            .find(|m| !m.sn.is_empty() && (m.name == n3f || m.name == ams_key || m.name == n3s))
        {
            unit.ams_sn = m.sn.clone();
        }
    }
}

fn active_client<'a>(
    lan_connected: bool,
    lan: &'a Option<AsyncClient>,
    cloud: &'a Option<AsyncClient>,
) -> Option<&'a AsyncClient> {
    if lan_connected {
        lan.as_ref().or(cloud.as_ref())
    } else {
        cloud.as_ref().or(lan.as_ref())
    }
}

async fn send_and_wait_inline(
    client: &AsyncClient,
    serial: &str,
    payload: String,
    wait_report: Duration,
    rx_ev: &mut mpsc::Receiver<TransportMsg>,
    pending_replies: &mut Vec<PendingReply>,
    config_dir: &std::path::Path,
) -> Result<Option<String>, MqttSessionError> {
    let sent_seq = extract_sequence_id(&payload);
    let sent_cmd = extract_command_name(&payload);
    client
        .publish(
            request_topic(serial),
            QoS::AtMostOnce,
            false,
            payload.into_bytes(),
        )
        .await
        .map_err(|err| MqttSessionError::Message(err.to_string()))?;
    if wait_report.is_zero() {
        return Ok(None);
    }
    let deadline = Instant::now() + wait_report;
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left.min(Duration::from_millis(300)), rx_ev.recv()).await {
            Ok(Some(TransportMsg::Report { payload: body, .. })) => {
                if let Some(pem) = parse_printer_cert(&body) {
                    if !serial.is_empty() {
                        let _ = save_device_cert(config_dir, serial, &pem);
                    }
                }
                if is_command_reply(&body, sent_seq.as_deref(), sent_cmd.as_deref()) {
                    return Ok(Some(body));
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => continue,
        }
    }
    let _ = pending_replies;
    Ok(None)
}

/// Replace `sequence_id` with a fresh counter value before retrying after `84033545`.
pub(crate) fn bump_sequence_id(payload: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(payload) else {
        return payload.to_string();
    };
    let fresh = next_sequence_id().to_string();
    for key in ["print", "upgrade", "liveview", "security", "system", "info"] {
        if let Some(obj) = v.get_mut(key).and_then(Value::as_object_mut) {
            if obj.contains_key("sequence_id") {
                obj.insert("sequence_id".into(), Value::String(fresh));
                return v.to_string();
            }
        }
    }
    payload.to_string()
}

async fn drive_mqtt_leg(
    _client: AsyncClient,
    mut eventloop: rumqttc::EventLoop,
    serial: String,
    from_lan: bool,
    tx: mpsc::Sender<TransportMsg>,
) {
    loop {
        match eventloop.poll().await {
            Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                if tx.send(TransportMsg::Connected { from_lan }).await.is_err() {
                    break;
                }
            }
            Ok(Event::Incoming(Incoming::Publish(p))) => {
                let payload = String::from_utf8_lossy(&p.payload).into_owned();
                if tx
                    .send(TransportMsg::Report { from_lan, payload })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(_) => {}
            Err(err) => {
                let reason = format!(
                    "{} MQTT ({serial}): {err}",
                    if from_lan { "LAN" } else { "Cloud" }
                );
                if tx
                    .send(TransportMsg::Disconnected { from_lan, reason })
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_priority_fsm_defer_close_and_6s_failback() {
        let t0 = Instant::now();
        let mut fsm = LanPriorityFsm::new(Duration::from_secs(6));
        assert_eq!(fsm.mode(), TransportMode::CloudSubscribed);
        assert!(!fsm.should_suppress_cloud_report_subscribe());

        // First LAN report switches to LanPreferred and defer-closes cloud reports.
        assert_eq!(
            fsm.on_lan_report(t0),
            FailbackAction::UnsubscribeCloudReports
        );
        assert_eq!(fsm.mode(), TransportMode::LanPreferred);
        assert!(fsm.should_suppress_cloud_report_subscribe());

        // Subsequent LAN reports stay LanPreferred with no redundant unsubscribe.
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(fsm.on_lan_report(t1), FailbackAction::None);

        // Watchdog at +5s (< 6s) keeps LanPreferred.
        assert_eq!(
            fsm.on_watchdog_tick(t1 + Duration::from_secs(5)),
            FailbackAction::None
        );
        assert_eq!(fsm.mode(), TransportMode::LanPreferred);

        // Watchdog at +6s triggers failback to CloudSubscribed.
        assert_eq!(
            fsm.on_watchdog_tick(t1 + Duration::from_secs(6)),
            FailbackAction::SubscribeCloudReports
        );
        assert_eq!(fsm.mode(), TransportMode::CloudSubscribed);
        assert!(!fsm.should_suppress_cloud_report_subscribe());
    }

    #[test]
    fn lan_priority_fsm_immediate_failback_on_disconnect() {
        let t0 = Instant::now();
        let mut fsm = LanPriorityFsm::new(Duration::from_secs(6));
        assert_eq!(
            fsm.on_lan_report(t0),
            FailbackAction::UnsubscribeCloudReports
        );
        assert_eq!(
            fsm.on_lan_disconnect(),
            FailbackAction::SubscribeCloudReports
        );
        assert_eq!(fsm.mode(), TransportMode::CloudSubscribed);
        // Second disconnect while already on cloud is a no-op.
        assert_eq!(fsm.on_lan_disconnect(), FailbackAction::None);
    }

    #[test]
    fn bump_sequence_id_updates_print_and_upgrade() {
        let p = r#"{"print":{"command":"pause","sequence_id":"20001"}}"#;
        let bumped = bump_sequence_id(p);
        let v: Value = serde_json::from_str(&bumped).unwrap();
        assert_eq!(v["print"]["command"], "pause");
        assert_ne!(v["print"]["sequence_id"], "20001");
    }

    #[test]
    #[ignore = "live read-only hardware check against real LAN printer & cloud account"]
    fn live_readonly_h2c_smoke() {
        let host = std::env::var("OBN_PRINTER_IP").unwrap_or_else(|_| "192.168.1.165".into());
        let cfg_dir = crate::credentials::default_config_dir();

        // 1. Multi-NIC SSDP discovery (with VPN/firewall ARP fallback)
        let discovered = crate::ssdp::discover(Duration::from_secs(4)).unwrap_or_default();
        eprintln!("[live-ssdp] found {} printer(s)", discovered.len());
        for p in &discovered {
            eprintln!(
                "  serial={} ip={} name={} type={} bind={}",
                crate::cloud_api::redact_id(&p.dev_id),
                p.dev_ip,
                p.dev_name,
                p.dev_type,
                p.bind_state
            );
        }
        assert!(
            discovered.iter().any(|p| p.dev_ip == host),
            "expected discover() to find printer at {host}"
        );

        // 2. Cloud auto-refresh bind list
        let devices =
            crate::cloud_api::CloudApi::run_with_refresh(&cfg_dir, |api| api.list_devices())
                .expect("cloud list_devices with auto-refresh");
        eprintln!("[live-cloud] bound devices={}", devices.len());
        let target = devices
            .iter()
            .find(|d| !crate::studio_import::is_dummy_serial(&d.dev_id))
            .expect("at least one real bound device");
        let serial = target.dev_id.clone();
        let access_code = crate::studio_import::load_lan_codes(&cfg_dir)
            .get(&serial)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.access_code.clone());
        eprintln!(
            "[live-target] serial={} name={} model={} online={}",
            crate::cloud_api::redact_id(&serial),
            target.name,
            target.dev_name,
            target.online
        );

        // 3. Persistent MqttSession: wait_connected + 19 modules + real name + print_options + HMS
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut cfg = SessionConfig::new(&serial);
            cfg.lan_host = Some(host.clone());
            cfg.lan_access_code = Some(access_code.clone());
            let sess = MqttSession::spawn(cfg);
            sess.wait_connected(Duration::from_secs(8))
                .await
                .expect("wait_connected");
            assert!(sess.is_connected());
            // Wait up to 4s for full push_status + get_version modules
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let snap = sess.snapshot();
                if !snap.machine.module_versions.is_empty() && snap.machine.print_options.parsed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let snap = sess.snapshot();
            eprintln!(
                "[live-mqtt] transport={:?} name={:?} subtask={:?} state={} modules={} opts_parsed={} xcam_cfg_present={} light1={} light2={} hms={} ams_units={}",
                snap.transport,
                snap.machine.name,
                snap.machine.subtask_name,
                snap.machine.gcode_state,
                snap.machine.module_versions.len(),
                snap.machine.print_options.parsed,
                snap.machine.xcam.cfg_present,
                snap.machine.chamber_light_on,
                snap.machine.chamber_light2_on,
                snap.machine.hms.len(),
                snap.ams.units.len(),
            );
            for u in &snap.ams.units {
                eprintln!(
                    "  [live-ams] unit={} type={} sn_present={} humidity={:?}",
                    u.id,
                    u.ams_type,
                    !u.ams_sn.is_empty(),
                    u.humidity
                );
            }
            let cat = crate::hms::HmsCatalog::load_for_device(&cfg_dir, &serial, "en");
            for code in &snap.machine.hms {
                let res = cat.resolve_hms(*code, &serial);
                let labels: Vec<&str> = res.actions.iter().map(|a| a.label.as_str()).collect();
                eprintln!(
                    "  [live-hms] code={} actions={:?} msg={:?}",
                    res.long_error_code, labels, res.message
                );
                assert!(
                    !labels.contains(&"Action"),
                    "unexpected fallback 'Action' label for live H2C HMS"
                );
            }
            assert!(
                !snap.machine.module_versions.is_empty(),
                "expected module_versions to be preserved across push_status updates"
            );
            assert_ne!(
                snap.machine.name, snap.machine.subtask_name,
                "machine.name must not be overwritten by subtask_name"
            );
            assert_eq!(snap.transport, TransportMode::LanPreferred);
            sess.shutdown().await;
        });

        // 4. :6000 storage path inference & filtering + mem:/26 probe
        let mut t6 =
            crate::tunnel6000::TlsTunnel6000Client::connect(&host, &access_code, Some(&serial))
                .expect("connect :6000");
        let ab = t6.media_ability().expect("media_ability");
        eprintln!(
            "[live-6000] api={} storage={:?} upload_storage={:?}",
            ab.api_version, ab.storage, ab.upload_storage
        );
        let emmc = t6.list_models("emmc").expect("list emmc");
        let udisk_res = t6.list_models("udisk");
        match &udisk_res {
            Ok(udisk) => {
                eprintln!(
                    "[live-6000] emmc_models={} udisk_models={}",
                    emmc.len(),
                    udisk.len()
                );
                assert!(
                    udisk.iter().all(|e| !e.path.starts_with("/userdata/")),
                    "udisk listing must not include /userdata/ eMMC paths"
                );
            }
            Err(crate::tunnel6000::Tunnel6000Error::WireError {
                result: crate::tunnel6000::RESULT_STORAGE_UNAVAILABLE,
                ..
            }) => {
                eprintln!(
                    "[live-6000] emmc_models={} udisk=STORAGE_UNAVAILABLE (no USB stick inserted)",
                    emmc.len()
                );
            }
            Err(err) => panic!("list udisk unexpected error: {err}"),
        }
        let prev_res = t6.download_printer_preview();
        match &prev_res {
            Ok(bytes) => eprintln!("[live-6000] mem:/26 ok bytes={}", bytes.len()),
            Err(err) => eprintln!("[live-6000] mem:/26 err={err}"),
        }
    }
}
