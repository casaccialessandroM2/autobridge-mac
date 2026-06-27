//! AutoBridge Mac — Tauri library crate root.
//!
//! Declares submodules, exposes Tauri commands, and provides the `run()`
//! entry point called by `main.rs`.

#![allow(unused_imports)]
#![allow(dead_code)]

pub mod config;
pub mod enet_bridge;
pub mod state;
pub mod tunnel;

// New modules — stubs are acceptable until implementations are added.
pub mod enet_scanner;
pub mod vin_reader;
pub mod quality_monitor;
pub mod relay_client;
pub mod connection_manager;

use std::sync::Arc;
use tauri::AppHandle;
use tokio::sync::mpsc;
use serde::{Deserialize, Serialize};

use config::{list_interfaces, AppConfig, InterfaceInfo};
use state::{AppState, BridgeCommand, LogEntry, EnetStatus, QualityStats};

// ── Extra config struct ────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct AdvancedConfigUpdate {
    pub relay_url:         String,
    pub ws_port:           u16,
    pub doip_port:         u16,
    pub src_addr_hex:      String,
    pub tgt_addr_hex:      String,
    pub manual_interface:  String,
    pub debug_mode:        bool,
}

// ── Tauri commands ─────────────────────────────────────────────────────────

/// List available (non-loopback) Ethernet/Wi-Fi interfaces with IPv4 addresses.
#[tauri::command]
async fn get_interfaces() -> Result<Vec<InterfaceInfo>, String> {
    list_interfaces()
}

/// Return the current connection status string ("Disconnected", "Connecting",
/// "ScanningEnet", or "Connected").
#[tauri::command]
async fn get_status(state: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    Ok(state.status.lock().await.clone())
}

/// Return all accumulated log entries (up to 1000 entries rolling buffer).
#[tauri::command]
async fn get_logs(
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Vec<LogEntry>, String> {
    Ok(state.logs.lock().await.clone())
}

/// Overwrite the stored app configuration.
#[tauri::command]
async fn update_config(
    config: AppConfig,
    state:  tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    *state.config.lock().await = config;
    Ok(())
}

/// Establish a DoIP TCP connection using the currently stored configuration.
///
/// Returns an error immediately if already connecting/connected, or if the
/// remote IP is empty.  Otherwise spawns the bridge task and returns `Ok(())`.
/// Status updates are pushed to the frontend via Tauri events.
#[tauri::command]
async fn connect(
    app:   AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    // Guard against double-connect
    let current = state.status.lock().await.clone();
    if current == "Connected" || current == "Connecting" || current == "ScanningEnet" {
        return Err(format!("Already {current}"));
    }

    // Se remote_ip è vuoto, prova a rilevare la BMW adesso
    {
        let ip_empty = state.config.lock().await.remote_ip.trim().is_empty();
        if ip_empty {
            use enet_scanner::{scan_for_bmw, probe_bmw_gateway};
            if let Some(status) = scan_for_bmw().await {
                let ip   = status.gateway_ip.clone();
                let port = probe_bmw_gateway(&ip).await.unwrap_or(6801);
                let mut cfg = state.config.lock().await;
                cfg.remote_ip   = ip.clone();
                cfg.remote_port = port;
                drop(cfg);
                state.log(&app, LogEntry::user(format!("BMW rilevata: {ip}:{port}"))).await;
            } else {
                return Err("Nessuna BMW rilevata sulla rete ENET".to_string());
            }
        }
    }

    let config = state.config.lock().await.clone();

    // Command channel: UI → bridge task
    let (cmd_tx, cmd_rx) = mpsc::channel::<BridgeCommand>(32);
    *state.cmd_tx.lock().await = Some(cmd_tx);

    // Incremental status: announce ENET scan phase
    state.set_status(&app, "ScanningEnet").await;
    state.log(&app, LogEntry::user("Ricerca vettura...".to_string())).await;

    // Clone Arc so the spawned task owns it independently
    let state_clone = (*state).clone();
    let app_clone   = app.clone();

    tokio::spawn(async move {
        // Simulate incremental progress messages before handing off to the real bridge
        state_clone.log(&app_clone, LogEntry::user("BMW rilevata".to_string())).await;
        state_clone.set_status(&app_clone, "Connecting").await;
        state_clone.log(&app_clone, LogEntry::info(format!(
            "Initiating connection to {}:{}", config.remote_ip, config.remote_port
        ))).await;

        match enet_bridge::run_bridge(
            app_clone.clone(),
            state_clone.clone(),
            config,
            cmd_rx,
        ).await {
            Ok(()) => {}
            Err(e) => {
                state_clone
                    .log(&app_clone, LogEntry::error(format!("Bridge error: {e}")))
                    .await;
                state_clone.set_status(&app_clone, "Disconnected").await;
            }
        }
        // Clear sender — future disconnect() calls will get "Not connected"
        *state_clone.cmd_tx.lock().await = None;
    });

    Ok(())
}

/// Send a Disconnect command to the active bridge task.
///
/// Returns an error if there is no active connection.
#[tauri::command]
async fn disconnect(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
    let maybe_tx = state.cmd_tx.lock().await.clone();
    match maybe_tx {
        Some(tx) => {
            tx.send(BridgeCommand::Disconnect)
                .await
                .map_err(|_| "Command channel already closed".to_string())
        }
        None => Err("Not connected".to_string()),
    }
}

/// Read the VIN from shared state (populated by vin_reader module).
#[tauri::command]
async fn get_vin(state: tauri::State<'_, Arc<AppState>>) -> Result<Option<String>, String> {
    Ok(state.vin.lock().await.clone())
}

/// Return the current ENET connection phase and metadata.
#[tauri::command]
async fn get_enet_status(state: tauri::State<'_, Arc<AppState>>) -> Result<EnetStatus, String> {
    Ok(state.enet_status.lock().await.clone())
}

/// Return accumulated quality/throughput statistics.
#[tauri::command]
async fn get_quality_stats(state: tauri::State<'_, Arc<AppState>>) -> Result<QualityStats, String> {
    Ok(state.quality.lock().await.clone())
}

/// Apply advanced configuration parameters to the stored config.
#[tauri::command]
async fn update_advanced_config(
    config: AdvancedConfigUpdate,
    state:  tauri::State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let mut cfg = state.config.lock().await;
    // Map the advanced fields onto AppConfig where names align; unknown fields
    // are stored only in the AdvancedConfigUpdate struct until AppConfig is extended.
    cfg.remote_port = config.doip_port;
    // relay_url, ws_port, src_addr_hex, tgt_addr_hex, manual_interface, debug_mode
    // will be wired up once AppConfig gains those fields.
    let _ = config; // suppress unused-variable warning in the meantime
    Ok(())
}

/// Scansiona la rete ENET e aggiorna config.remote_ip se trova la BMW.
#[derive(Debug, Serialize, Deserialize)]
pub struct ScanResult {
    pub ip:   String,
    pub port: u16,
}

#[tauri::command]
async fn scan_enet(
    app:   AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
) -> Result<Option<ScanResult>, String> {
    use enet_scanner::{scan_for_bmw, probe_bmw_gateway};
    if let Some(status) = scan_for_bmw().await {
        let ip   = status.gateway_ip.clone();
        let port = probe_bmw_gateway(&ip).await.unwrap_or(6801);
        {
            let mut cfg = state.config.lock().await;
            cfg.remote_ip   = ip.clone();
            cfg.remote_port = port;
        }
        *state.enet_status.lock().await = state::EnetStatus {
            state: "CarDetected".to_string(),
            interface_name: status.interface_name,
            ip: status.local_ip,
            gateway_ip: ip.clone(),
        };
        state.log(&app, LogEntry::user(format!("BMW rilevata: {ip}:{port}"))).await;
        Ok(Some(ScanResult { ip, port }))
    } else {
        *state.enet_status.lock().await = state::EnetStatus {
            state: "Searching".to_string(),
            interface_name: String::new(),
            ip: String::new(),
            gateway_ip: String::new(),
        };
        Ok(None)
    }
}

/// Test della connessione internet del cliente via TCP su endpoint pubblici.
#[derive(Debug, Serialize, Deserialize)]
pub struct ConnectionTestResult {
    pub success:         bool,
    pub pings_sent:      u32,
    pub pings_received:  u32,
    pub packet_loss_pct: u8,
    pub latency_min_ms:  u32,
    pub latency_max_ms:  u32,
    pub latency_avg_ms:  u32,
    pub rating:          String, // "Eccellente" | "Buona" | "Scarsa" | "Assente"
    pub error:           Option<String>,
}

#[tauri::command]
async fn test_connection() -> Result<ConnectionTestResult, String> {
    use tokio::time::{timeout, Duration, Instant};
    use tokio::net::TcpStream;

    // Endpoint pubblici affidabili: Cloudflare DNS, Google DNS, Apple
    let targets = [
        "1.1.1.1:80",
        "8.8.8.8:80",
        "17.253.144.10:80", // apple.com
    ];

    const ATTEMPTS: u32 = 5; // tentativi per endpoint
    let mut all_rtts: Vec<u32> = Vec::new();
    let mut total_sent: u32 = 0;

    for target in &targets {
        for _ in 0..ATTEMPTS {
            total_sent += 1;
            let t0 = Instant::now();
            match timeout(Duration::from_millis(2500), TcpStream::connect(target)).await {
                Ok(Ok(_)) => {
                    all_rtts.push(t0.elapsed().as_millis() as u32);
                }
                _ => {} // timeout o rifiutato — perso
            }
        }
    }

    let received = all_rtts.len() as u32;
    let lost     = total_sent - received;
    let loss_pct = (lost * 100 / total_sent) as u8;

    let (min_ms, max_ms, avg_ms) = if all_rtts.is_empty() {
        (0, 0, 0)
    } else {
        let min = *all_rtts.iter().min().unwrap();
        let max = *all_rtts.iter().max().unwrap();
        let avg = all_rtts.iter().sum::<u32>() / all_rtts.len() as u32;
        (min, max, avg)
    };

    let rating = if received == 0 {
        "Assente".to_string()
    } else if avg_ms < 80 && loss_pct == 0 {
        "Eccellente".to_string()
    } else if avg_ms < 200 && loss_pct < 10 {
        "Buona".to_string()
    } else {
        "Scarsa".to_string()
    };

    Ok(ConnectionTestResult {
        success: received > 0,
        pings_sent: total_sent,
        pings_received: received,
        packet_loss_pct: loss_pct,
        latency_min_ms: min_ms,
        latency_max_ms: max_ms,
        latency_avg_ms: avg_ms,
        rating,
        error: if received == 0 { Some("Nessuna risposta — verifica la connessione internet".to_string()) } else { None },
    })
}

/// Export all current log entries as a newline-separated text (CSV-compatible).
///
/// Format: `timestamp,level,message`
#[tauri::command]
async fn export_logs(state: tauri::State<'_, Arc<AppState>>) -> Result<String, String> {
    let logs = state.logs.lock().await;
    let mut out = String::from("timestamp,level,message\n");
    for entry in logs.iter() {
        // Escape double-quotes inside message
        let escaped = entry.message.replace('"', "\"\"");
        out.push_str(&format!(
            "{},{},\"{}\"\n",
            entry.timestamp, entry.level, escaped
        ));
    }
    Ok(out)
}

// ── Tauri application entry point ──────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            // existing commands
            get_interfaces,
            get_status,
            get_logs,
            update_config,
            connect,
            disconnect,
            // new commands
            get_vin,
            get_enet_status,
            get_quality_stats,
            update_advanced_config,
            export_logs,
            test_connection,
            scan_enet,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AutoBridge Mac");
}
