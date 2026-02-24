// src/main.rs — osc-keystroke-daemon
//
// Cargo.toml dependencies:
// [dependencies]
// rosc      = "0.10"
// enigo     = "0.2"
// serde     = { version = "1", features = ["derive"] }
// serde_yaml = "0.9"
// tokio     = { version = "1", features = ["full"] }
// anyhow    = "1"
// tracing   = "0.1"
// tracing-subscriber = "0.3"

use anyhow::{Context, Result};
use enigo::{
    Button, Coordinate,
    Direction::{Click, Press, Release},
    Enigo, Key, Keyboard, Mouse, Settings,
};
use rosc::{OscMessage, OscPacket, OscType};
use serde::Deserialize;
use std::{collections::HashMap, fs, net::UdpSocket, path::Path};
use tracing::{debug, info, warn};

// ---------------------------------------------------------------------------
// Config types (mirrors osc_map.yaml)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Config {
    daemon: DaemonConfig,
    mappings: Vec<Mapping>,
}

#[derive(Debug, Deserialize)]
struct DaemonConfig {
    listen_address: String,
    listen_port: u16,
    log_level: String,
}

#[derive(Debug, Deserialize)]
struct Mapping {
    address: String,
    on_value: Option<ValueCondition>,
    action: Action,
}

#[derive(Debug, Deserialize)]
struct ValueCondition {
    condition: Condition,
    threshold: f64,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Condition {
    Eq,
    Gt,
    Lt,
    Gte,
    Lte,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Action {
    Key {
        key: String,
    },
    KeyCombo {
        modifiers: Vec<String>,
        key: String,
    },
    KeySequence {
        keys: Vec<String>,
    },
    Text {
        text: String,
    },
    MouseMove {
        mode: MouseMoveMode,
        scale: Option<f64>,
        screen_width: Option<i32>,
        screen_height: Option<i32>,
    },
    MouseButton {
        button: MouseBtn,
        event: MouseEvent,
    },
    MouseScroll {
        axis: ScrollAxis,
        scale: f64,
    },
    Multi {
        actions: Vec<Action>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MouseMoveMode {
    Relative,
    Absolute,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MouseBtn {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MouseEvent {
    Click,
    Press,
    Release,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ScrollAxis {
    Vertical,
    Horizontal,
}

// ---------------------------------------------------------------------------
// Key name → enigo Key mapping
// ---------------------------------------------------------------------------

fn parse_key(name: &str) -> Option<Key> {
    // Handle printable single chars
    if name.len() == 1 {
        let c = name.chars().next().unwrap();
        return Some(Key::Unicode(c));
    }
    match name.to_ascii_lowercase().as_str() {
        "escape" | "esc" => Some(Key::Escape),
        "space" => Some(Key::Space),
        "return" | "enter" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "backspace" => Some(Key::Backspace),
        "delete" | "del" => Some(Key::Delete),
        "left" => Some(Key::LeftArrow),
        "right" => Some(Key::RightArrow),
        "up" => Some(Key::UpArrow),
        "down" => Some(Key::DownArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        "f1" => Some(Key::F1),
        "f2" => Some(Key::F2),
        "f3" => Some(Key::F3),
        "f4" => Some(Key::F4),
        "f5" => Some(Key::F5),
        "f6" => Some(Key::F6),
        "f7" => Some(Key::F7),
        "f8" => Some(Key::F8),
        "f9" => Some(Key::F9),
        "f10" => Some(Key::F10),
        "f11" => Some(Key::F11),
        "f12" => Some(Key::F12),
        "print" => Some(Key::Print),
        _ => None,
    }
}

fn parse_modifier(name: &str) -> Option<Key> {
    match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(Key::Control),
        "alt" => Some(Key::Alt),
        "shift" => Some(Key::Shift),
        "super" | "meta" => Some(Key::Meta),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Condition evaluation
// ---------------------------------------------------------------------------

fn first_float(args: &[OscType]) -> Option<f64> {
    args.iter().find_map(|a| match a {
        OscType::Float(f) => Some(*f as f64),
        OscType::Double(d) => Some(*d),
        OscType::Int(i) => Some(*i as f64),
        _ => None,
    })
}

fn condition_met(cond: &ValueCondition, args: &[OscType]) -> bool {
    let Some(val) = first_float(args) else {
        return true; // no float arg → always fire
    };
    match cond.condition {
        Condition::Eq => (val - cond.threshold).abs() < f64::EPSILON,
        Condition::Gt => val > cond.threshold,
        Condition::Lt => val < cond.threshold,
        Condition::Gte => val >= cond.threshold,
        Condition::Lte => val <= cond.threshold,
    }
}

// ---------------------------------------------------------------------------
// Action execution
// ---------------------------------------------------------------------------

fn execute_action(action: &Action, args: &[OscType], enigo: &mut Enigo) -> Result<()> {
    match action {
        Action::Key { key } => {
            if let Some(k) = parse_key(key) {
                enigo.key(k, Click)?;
            } else {
                warn!("Unknown key: {}", key);
            }
        }

        Action::KeyCombo { modifiers, key } => {
            // Press modifiers
            for m in modifiers {
                if let Some(mk) = parse_modifier(m) {
                    enigo.key(mk, Press)?;
                }
            }
            // Press & release main key
            if let Some(k) = parse_key(key) {
                enigo.key(k, Click)?;
            }
            // Release modifiers in reverse
            for m in modifiers.iter().rev() {
                if let Some(mk) = parse_modifier(m) {
                    enigo.key(mk, Release)?;
                }
            }
        }

        Action::KeySequence { keys } => {
            for k in keys {
                // If it contains newline or special chars, type as text
                if k.len() > 1 && parse_key(k).is_none() {
                    enigo.text(k)?;
                } else if let Some(ek) = parse_key(k) {
                    enigo.key(ek, Click)?;
                }
            }
        }

        Action::Text { text } => {
            enigo.text(text)?;
        }

        Action::MouseButton { button, event } => {
            let btn = match button {
                MouseBtn::Left => Button::Left,
                MouseBtn::Right => Button::Right,
                MouseBtn::Middle => Button::Middle,
            };
            let dir = match event {
                MouseEvent::Click => Click,
                MouseEvent::Press => Press,
                MouseEvent::Release => Release,
            };
            enigo.button(btn, dir)?;
        }

        Action::MouseMove {
            mode,
            scale,
            screen_width,
            screen_height,
        } => {
            // Expect two float args: x and y
            let x_raw = first_float(args).unwrap_or(0.0);
            let y_raw = args
                .iter()
                .skip(1)
                .find_map(|a| match a {
                    OscType::Float(f) => Some(*f as f64),
                    _ => None,
                })
                .unwrap_or(0.0);

            match mode {
                MouseMoveMode::Relative => {
                    let s = scale.unwrap_or(500.0);
                    let dx = (x_raw * s) as i32;
                    let dy = ((y_raw) * s) as i32;
                    enigo.move_mouse(dx, dy, Coordinate::Rel)?;
                }
                MouseMoveMode::Absolute => {
                    let sw = screen_width.unwrap_or(1920) as f64;
                    let sh = screen_height.unwrap_or(1080) as f64;
                    let ax = (x_raw * sw) as i32;
                    let ay = (y_raw * sh) as i32;
                    enigo.move_mouse(ax, ay, Coordinate::Abs)?;
                }
            }
        }

        Action::MouseScroll { axis, scale } => {
            let val = first_float(args).unwrap_or(0.5);
            let ticks = ((val - 0.5) * scale) as i32;
            match axis {
                ScrollAxis::Vertical => enigo.scroll(ticks, enigo::Axis::Vertical)?,
                ScrollAxis::Horizontal => enigo.scroll(ticks, enigo::Axis::Horizontal)?,
            }
        }

        Action::Multi { actions } => {
            for a in actions {
                execute_action(a, args, enigo)?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn find_config_path() -> Result<String> {
    // 1. Explicit CLI argument — use as-is, let the read fail with a clear error
    if let Some(path) = std::env::args().nth(1) {
        return Ok(path);
    }

    // 2. Current working directory
    if Path::new("osc_map.yaml").exists() {
        return Ok("osc_map.yaml".to_string());
    }

    // 3. ~/.config/osc_map.yaml
    if let Ok(home) = std::env::var("HOME") {
        let home_cfg = format!("{}/.config/osc-to-keyboard-mouse/osc_map.yaml", home);
        if Path::new(&home_cfg).exists() {
            return Ok(home_cfg);
        }
    }

    anyhow::bail!(
        "Config file not found. Searched: osc_map.yaml, ~/.config/osc-to-keyboard-mouse/osc_map.yaml. \
         Pass a path explicitly as the first argument."
    )
}

fn main() -> Result<()> {
    // Load config
    let config_path = find_config_path()?;
    let config_str = fs::read_to_string(&config_path)
        .with_context(|| format!("Failed to read config: {}", config_path))?;
    let config: Config = serde_yaml::from_str(&config_str)
        .context("Failed to parse config YAML")?;

    // Init tracing
    let level = match config.daemon.log_level.as_str() {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt().with_max_level(level).init();

    // Build address → mapping index for O(1) lookup
    let mut lookup: HashMap<String, usize> = HashMap::with_capacity(config.mappings.len());
    for (i, m) in config.mappings.iter().enumerate() {
        lookup.insert(m.address.clone(), i);
    }

    // Bind UDP socket
    let bind_addr = format!(
        "{}:{}",
        config.daemon.listen_address, config.daemon.listen_port
    );
    let socket = UdpSocket::bind(&bind_addr)
        .with_context(|| format!("Failed to bind to {}", bind_addr))?;
    info!("OSC daemon listening on {}", bind_addr);

    let mut enigo = Enigo::new(&Settings::default())
        .context("Failed to create Enigo instance")?;
    let mut buf = vec![0u8; 4096];

    loop {
        let (size, _peer) = socket.recv_from(&mut buf)?;
        let packet = match rosc::decoder::decode_udp(&buf[..size]) {
            Ok((_, p)) => p,
            Err(e) => {
                warn!("OSC decode error: {}", e);
                continue;
            }
        };

        match packet {
            OscPacket::Message(msg) => handle_message(&msg, &config, &lookup, &mut enigo),
            OscPacket::Bundle(bundle) => {
                for p in bundle.content {
                    if let OscPacket::Message(msg) = p {
                        handle_message(&msg, &config, &lookup, &mut enigo);
                    }
                }
            }
        }
    }
}

fn handle_message(
    msg: &OscMessage,
    config: &Config,
    lookup: &HashMap<String, usize>,
    enigo: &mut Enigo,
) {
    debug!("OSC {} {:?}", msg.addr, msg.args);

    let Some(&idx) = lookup.get(&msg.addr) else {
        debug!("No mapping for {}", msg.addr);
        return;
    };

    let mapping = &config.mappings[idx];

    if let Some(cond) = &mapping.on_value
        && !condition_met(cond, &msg.args)
    {
        return;
    }

    if let Err(e) = execute_action(&mapping.action, &msg.args, enigo) {
        warn!("Action error for {}: {}", msg.addr, e);
    } else {
        info!("Executed action for {}", msg.addr);
    }
}
