// jitserverd: a headless, SideJITServer-compatible front end for the device
// and script code from JITserver (https://github.com/CelloSerenity/JITserver,
// AGPL-3.0). `device.rs` and `scripts.rs` are copied from that project with
// a few items made `pub`; everything in this file is new.
//
// LiveContainer (and anything else that talks to SideJITServer) sends
//     GET http://HOST:PORT/<UDID>/<bundle id or app name>
// and this daemon answers the same routes, so you can keep using
// LiveContainer's "SideJITServer/JITStreamer 2.0" enabler with Address + UDID.

#![allow(dead_code, unused_imports, unused_variables, unused_mut)]

mod device;
mod scripts;

use std::{
    env, fs,
    io::{self, Write},
    net::UdpSocket,
    path::{Path, PathBuf},
    process::{Command, exit},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use idevice::{
    IdeviceService, installation_proxy::InstallationProxyClient, provider::IdeviceProvider,
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

use device::{ActiveDebugSession, DeviceConnection, WorkerEvent};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const BUNDLED_SCRIPTS: [(&str, &str); 4] = [
    ("Geode.js", include_str!("../scripts/Geode.js")),
    ("legacy.js", include_str!("../scripts/legacy.js")),
    ("maciOS.js", include_str!("../scripts/maciOS.js")),
    ("universal.js", include_str!("../scripts/universal.js")),
];

// ---------------------------------------------------------------------------
// CLI (mirrors SideJITServer's flags)
// ---------------------------------------------------------------------------

struct Config {
    port: u16,
    show_installed: bool,
    verbose: u8,
    pair: bool,
    file: Option<String>,
    script: String,
    devices: Vec<(String, std::net::IpAddr)>,
}

fn print_help() {
    println!(
        "jitserverd {VERSION} - headless, SideJITServer-compatible JIT server (iOS 26+ capable)

Usage: jitserverd [OPTIONS]

Options (same as SideJITServer unless marked NEW):
  -P, --port <PORT>        Set the server port [default: 8080]
  -V, --version            Print the version and exit
  -i, --show-installed     Enable the /<udid>/all_apps debug route
  -T, --timeout <SECS>     Accepted for compatibility, ignored
  -v, --verbose            Increase verbosity (-v, -vv)
  -p, --pair               Pair with one USB device (uses idevicepair), then continue
  -f, --file <DIR>         Copy the device's pairing file to DIR
  -t, --tunnel             Accepted for compatibility, ignored
  -d, --device <UDID=IP>   NEW: reach a device directly by IP (e.g. Tailscale)
  -s, --script <NAME>      NEW: default JIT script for iOS 26+ TXM devices [default: universal.js]
  -h, --help               Print this help

Routes (GET):
  /                        {{device name: udid}}
  /ver                     version info
  /re                      re-check devices, developer disk image
  /<udid>                  apps with get-task-allow: [{{name, bundle, pid}}]
  /<udid>/all_apps         all apps (needs -i)
  /<udid>/re               refresh app list
  /<udid>/<app or bundle>  enable JIT   (optional: ?script=NAME  NEW)
  /scripts                 NEW: list scripts and the current default
  /script/<NAME>           NEW: change the default script at runtime

Custom scripts: put .js files in ~/.local/share/JITserver/scripts"
    );
}

fn take_value(args: &[String], i: &mut usize, inline: Option<String>, flag: &str) -> String {
    if let Some(v) = inline {
        return v;
    }
    *i += 1;
    match args.get(*i) {
        Some(v) => v.clone(),
        None => {
            eprintln!("Missing value for {flag}");
            exit(2)
        }
    }
}

fn parse_args() -> Config {
    let mut cfg = Config {
        port: 8080,
        show_installed: false,
        verbose: 0,
        pair: false,
        file: None,
        script: "universal.js".to_string(),
        devices: Vec::new(),
    };
    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match flag.as_str() {
            "-P" | "--port" => {
                let v = take_value(&args, &mut i, inline, &flag);
                cfg.port = v.parse().unwrap_or_else(|_| {
                    eprintln!("Invalid port: {v}");
                    exit(2)
                });
            }
            "-V" | "--version" => {
                println!("jitserverd: {VERSION}\nSideJITServer-compatible");
                exit(0);
            }
            "-i" | "--show-installed" => cfg.show_installed = true,
            "-T" | "--timeout" => {
                let _ = take_value(&args, &mut i, inline, &flag);
            }
            "-v" | "--verbose" => cfg.verbose += 1,
            "-p" | "--pair" => cfg.pair = true,
            "-f" | "--file" => cfg.file = Some(take_value(&args, &mut i, inline, &flag)),
            "-t" | "--tunnel" => {}
            "-d" | "--device" => {
                let v = take_value(&args, &mut i, inline, &flag);
                let parsed = v
                    .split_once('=')
                    .and_then(|(u, ip)| Some((u.to_string(), ip.parse().ok()?)));
                match parsed {
                    Some(pair) => cfg.devices.push(pair),
                    None => {
                        eprintln!("--device expects UDID=IP, e.g. 0000-AAAA=100.64.0.2");
                        exit(2)
                    }
                }
            }
            "-s" | "--script" => cfg.script = take_value(&args, &mut i, inline, &flag),
            "-h" | "--help" => {
                print_help();
                exit(0);
            }
            f if f.starts_with('-')
                && !f.starts_with("--")
                && f.len() > 2
                && f[1..].chars().all(|c| c == 'v') =>
            {
                cfg.verbose += (f.len() - 1) as u8;
            }
            other => {
                eprintln!("Unknown option: {other}\n");
                print_help();
                exit(2);
            }
        }
        i += 1;
    }
    cfg
}

// ---------------------------------------------------------------------------
// Pairing (--pair): shells out to libimobiledevice's idevicepair
// ---------------------------------------------------------------------------

fn run_tool(tool: &str, args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new(tool)
        .args(args)
        .output()
        .with_context(|| format!("run {tool} (sudo apt install libimobiledevice-utils)"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text.trim().to_string()))
}

fn pair_mode(file: Option<&str>) -> Result<()> {
    println!("Attempting to pair to a device! (Ctrl+C to stop)");
    loop {
        let (valid, _) = run_tool("idevicepair", &["validate"])?;
        if valid {
            println!("Device is already paired and trusted.");
            break;
        }
        let (ok, text) = run_tool("idevicepair", &["pair"])?;
        println!("{text}");
        if ok {
            break;
        }
        println!("No devices, or not trusted yet.. (unlock the device and tap Trust)");
        thread::sleep(Duration::from_secs(3));
    }

    if let Some(dir) = file {
        let (_, ids) = run_tool("idevice_id", &["-l"])?;
        let udid = ids.lines().next().unwrap_or("").trim().to_string();
        if udid.is_empty() {
            println!("Could not read the device UDID; not writing a pairing file.");
        } else {
            let src = PathBuf::from("/var/lib/lockdown").join(format!("{udid}.plist"));
            let dst = Path::new(dir).join(format!("{udid}.plist"));
            println!("Writing {}!", dst.display());
            fs::copy(&src, &dst)
                .with_context(|| format!("copy {} (try running with sudo)", src.display()))?;
        }
    }

    print!("Continue? [y/N]: ");
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin().read_line(&mut line).ok();
    if !line.to_lowercase().contains('y') {
        exit(0);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Scripts
// ---------------------------------------------------------------------------

fn script_key(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    stem.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn app_support_dir() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("JITserver");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("JITserver");
    }
    PathBuf::from(".jitserver")
}

fn custom_scripts_dir() -> PathBuf {
    app_support_dir().join("scripts")
}

fn find_script(name: &str) -> Result<(String, String)> {
    let key = script_key(name);
    for (n, src) in BUNDLED_SCRIPTS.iter() {
        if script_key(n) == key {
            return Ok((n.to_string(), src.to_string()));
        }
    }
    let dir = custom_scripts_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) != Some("js") {
                continue;
            }
            let file_name = path.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if script_key(file_name) == key {
                return Ok((file_name.to_string(), fs::read_to_string(&path)?));
            }
        }
    }
    Err(anyhow!(
        "script {name:?} not found (bundled: universal, legacy, maciOS, Geode; custom scripts go in {})",
        dir.display()
    ))
}

fn list_scripts() -> Vec<String> {
    let mut names: Vec<String> = BUNDLED_SCRIPTS.iter().map(|(n, _)| n.to_string()).collect();
    if let Ok(entries) = fs::read_dir(custom_scripts_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) == Some("js") {
                if let Some(n) = path.file_name().and_then(|x| x.to_str()) {
                    names.push(n.to_string());
                }
            }
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Device worker. All device work runs on ONE dedicated thread with its own
// runtime (like JITserver's GUI worker), so requests are serialized and the
// debugger sessions never have to cross threads.
// ---------------------------------------------------------------------------

enum Route {
    Root,
    Ver,
    Refresh,
    Apps {
        udid: String,
        all: bool,
    },
    AppsRefresh {
        udid: String,
    },
    Enable {
        udid: String,
        target: String,
        script: Option<String>,
        attach_running: bool,
    },
    Scripts,
    SetScript(String),
}

struct Job {
    route: Route,
    reply: oneshot::Sender<(u16, String)>,
}

struct AppEntry {
    name: String,
    bundle: String,
    executable: String,
}

struct Session {
    pid: u32,
    finished: Arc<AtomicBool>,
    inner: ActiveDebugSession,
}

struct Worker {
    ev_tx: mpsc::Sender<WorkerEvent>,
    sessions: Vec<Session>,
    default_script: String,
    show_installed: bool,
}

enum Outcome {
    Done(String),
    NotFound(String),
}

fn err_json(e: impl std::fmt::Display) -> String {
    json!({ "ERROR": e.to_string() }).to_string()
}

async fn installed_apps(provider: &dyn IdeviceProvider, all: bool) -> Result<Vec<AppEntry>> {
    let mut client = InstallationProxyClient::connect(provider).await?;
    let apps = client.get_apps(Some("Any"), None).await?;
    let mut out = Vec::new();
    for (bundle, value) in apps {
        if !all && !device::has_get_task_allow(&value) {
            continue;
        }
        let dict = value.as_dictionary();
        let name = dict
            .and_then(|d| {
                d.get("CFBundleDisplayName")
                    .or_else(|| d.get("CFBundleName"))
                    .and_then(|v| v.as_string())
            })
            .unwrap_or(&bundle)
            .to_string();
        let executable = dict
            .and_then(|d| d.get("CFBundleExecutable"))
            .and_then(|v| v.as_string())
            .unwrap_or("")
            .to_string();
        out.push(AppEntry {
            name,
            bundle,
            executable,
        });
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.bundle.cmp(&b.bundle))
    });
    Ok(out)
}

impl Worker {
    fn prune(&mut self) {
        self.sessions.retain(|s| !s.finished.load(Ordering::SeqCst));
    }

    fn log(&self, message: String) {
        let _ = self.ev_tx.send(WorkerEvent::Log(message));
    }

    /// Mount the developer disk image / enable wireless debugging for every
    /// connected device, like JITserver's GUI does when a device is selected.
    async fn prepare_all(&self) {
        let devices = match device::refresh_devices().await {
            Ok(d) => d,
            Err(e) => {
                eprintln!("Could not list devices ({e:#}). Is usbmuxd (or netmuxd) running?");
                return;
            }
        };
        if devices.is_empty() {
            println!("No devices found yet. Plug in / unlock the device, then GET /re");
        }
        for d in devices {
            println!(
                "Device {} ({}) via {}",
                d.name,
                d.udid,
                d.connection.label()
            );
            let provider =
                match device::provider_for_udid_with_connection(&d.udid, d.connection).await {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("  {e:#}");
                        continue;
                    }
                };
            if d.connection == DeviceConnection::Usb {
                if let Err(e) = device::enable_wireless_debugging(&provider).await {
                    eprintln!("  could not enable wireless debugging: {e:#}");
                }
            }
            match device::query_developer_mode(&provider).await {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!(
                        "  Developer Mode is OFF. Turn it on in Settings > Privacy & Security."
                    );
                    continue;
                }
                Err(e) => eprintln!("  could not read Developer Mode: {e:#}"),
            }
            match device::ensure_developer_disk_image(&provider, true, || {
                println!("  downloading developer disk image...")
            })
            .await
            {
                Ok(true) => println!("  developer disk image ready"),
                Ok(false) => println!("  developer disk image not mounted"),
                Err(e) => eprintln!("  developer disk image: {e:#}"),
            }
        }
    }

    async fn handle(&mut self, route: Route) -> (u16, String) {
        self.prune();
        match route {
            Route::Root => match device::refresh_devices().await {
                Ok(devices) if !devices.is_empty() => {
                    let mut map = Map::new();
                    for d in devices {
                        map.insert(d.name, Value::String(d.udid));
                    }
                    (200, Value::Object(map).to_string())
                }
                Ok(_) => (200, err_json("Could not find any device!")),
                Err(e) => (500, err_json(format!("{e:#}"))),
            },
            Route::Ver => (
                200,
                json!({ "jitserverd": VERSION, "SideJITServer": "compatible" }).to_string(),
            ),
            Route::Refresh => {
                self.prepare_all().await;
                (200, json!({ "OK": "Refreshed!" }).to_string())
            }
            Route::Scripts => (
                200,
                json!({ "default": self.default_script, "scripts": list_scripts() }).to_string(),
            ),
            Route::SetScript(name) => match find_script(&name) {
                Ok((real, _)) => {
                    self.default_script = real.clone();
                    (
                        200,
                        json!({ "OK": format!("Default script is now {real}") }).to_string(),
                    )
                }
                Err(e) => (404, err_json(format!("{e:#}"))),
            },
            Route::Apps { udid, all } => {
                if all && !self.show_installed {
                    return (
                        511,
                        err_json("Did you forget to enable the debug flag? (-i)"),
                    );
                }
                let provider = match device::provider_for_udid(&udid).await {
                    Ok(p) => p,
                    Err(_) => return (404, err_json("Invalid path or could not find device!")),
                };
                match installed_apps(&provider, all).await {
                    Ok(apps) => {
                        let procs = device::list_processes(&udid).await.unwrap_or_default();
                        let list: Vec<Value> = apps
                            .iter()
                            .map(|a| {
                                let exe = if a.executable.is_empty() {
                                    &a.name
                                } else {
                                    &a.executable
                                };
                                let pid = procs
                                    .iter()
                                    .filter(|p| &p.name == exe)
                                    .map(|p| p.pid as i64)
                                    .max()
                                    .unwrap_or(-1);
                                json!({ "name": a.name, "bundle": a.bundle, "pid": pid })
                            })
                            .collect();
                        (200, Value::Array(list).to_string())
                    }
                    Err(e) => (500, err_json(format!("{e:#}"))),
                }
            }
            Route::AppsRefresh { udid } => match device::provider_for_udid(&udid).await {
                Ok(_) => (200, json!({ "OK": "Refreshed app list!" }).to_string()),
                Err(_) => (404, err_json("Invalid path or could not find device!")),
            },
            Route::Enable {
                udid,
                target,
                script,
                attach_running,
            } => {
                let provider = match device::provider_for_udid(&udid).await {
                    Ok(p) => p,
                    Err(_) => return (404, err_json("Invalid path or could not find device!")),
                };
                match self
                    .enable(&provider, &udid, &target, script, attach_running)
                    .await
                {
                    Ok(Outcome::Done(msg)) => {
                        (200, serde_json::to_string(&msg).unwrap_or_default())
                    }
                    Ok(Outcome::NotFound(msg)) => {
                        (404, serde_json::to_string(&msg).unwrap_or_default())
                    }
                    Err(e) => {
                        self.log(format!("enable JIT failed: {e:#}"));
                        (500, err_json(format!("{e:#}")))
                    }
                }
            }
        }
    }

    async fn enable(
        &mut self,
        provider: &dyn IdeviceProvider,
        udid: &str,
        target: &str,
        script: Option<String>,
        attach_running: bool,
    ) -> Result<Outcome> {
        let apps = installed_apps(provider, false).await?;
        let Some(app) = apps.iter().find(|a| a.name == target || a.bundle == target) else {
            return Ok(Outcome::NotFound(format!("Could not find {target:?}!")));
        };

        // Use the running process if there is one (LiveContainer's "Waiting
        // for JIT" screen); otherwise launch the app suspended and attach.
        let exe = if app.executable.is_empty() {
            &app.name
        } else {
            &app.executable
        };
        let processes = device::list_processes(udid).await?;
        let running = processes
            .iter()
            .filter(|p| &p.name == exe)
            .map(|p| p.pid)
            .max();
        // Like SideJITServer: by default kill the app and relaunch it suspended
        // with the debugger attached. LiveContainer kills and relaunches itself
        // when it starts the guest app, so attaching to the old process is useless.
        // Use ?attach=1 to attach to the running process instead (multitask / PID mode).
        let pid = match running {
            Some(pid) if attach_running => pid,
            Some(old) => {
                for s in self.sessions.iter().filter(|s| s.pid == old) {
                    s.inner.stop_requested.store(true, Ordering::SeqCst);
                }
                self.sessions.retain(|s| s.pid != old);
                device::launch_app_with(udid, &app.bundle, true, true).await?
            }
            None => device::launch_app_with(udid, &app.bundle, true, false).await?,
        };

        let (has_txm, is_ios_26) = device::check_requires_scripts(provider).await?;
        let needs_script = has_txm && is_ios_26;
        let chosen = if needs_script {
            let name = script.as_deref().unwrap_or(&self.default_script);
            Some(find_script(name)?)
        } else {
            None
        };

        // Stop any older script session on the same process.
        for s in self.sessions.iter().filter(|s| s.pid == pid) {
            s.inner.stop_requested.store(true, Ordering::SeqCst);
        }
        self.sessions.retain(|s| s.pid != pid);

        let session = device::attach_debugger(udid, pid).await?;

        match chosen {
            None => {
                let attach =
                    device::send_debug_command(&session, format!("vAttach;{pid:x}")).await?;
                self.log(format!("attached to {} (pid {pid}): {attach}", app.name));
                let detach = device::send_debug_command(&session, "D").await?;
                self.log(format!("detached from pid {pid}: {detach}"));
                Ok(Outcome::Done(format!("Enabled JIT for {:?}!", app.name)))
            }
            Some((script_name, source)) => {
                let finished = Arc::new(AtomicBool::new(false));
                let ctx = scripts::ScriptContext {
                    name: script_name.clone(),
                    pid,
                    debug_proxy: Arc::clone(&session.debug_proxy),
                    event_tx: self.ev_tx.clone(),
                    tokio_handle: tokio::runtime::Handle::current(),
                    stop_requested: Arc::clone(&session.stop_requested),
                };
                let done_flag = Arc::clone(&finished);
                let tx = self.ev_tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = scripts::run_script(ctx, source) {
                        let _ = tx.send(WorkerEvent::Log(format!("script error: {e:#}")));
                    }
                    done_flag.store(true, Ordering::SeqCst);
                });
                self.sessions.push(Session {
                    pid,
                    finished,
                    inner: session,
                });
                Ok(Outcome::Done(format!(
                    "Enabled JIT for {:?}! (script {script_name} running)",
                    app.name
                )))
            }
        }
    }
}

fn spawn_worker(
    ev_tx: mpsc::Sender<WorkerEvent>,
    default_script: String,
    show_installed: bool,
) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        let mut worker = Worker {
            ev_tx,
            sessions: Vec::new(),
            default_script,
            show_installed,
        };
        println!("Preparing devices (first run may download the developer disk image)...");
        runtime.block_on(worker.prepare_all());
        println!("Ready.");
        while let Ok(job) = rx.recv() {
            let (status, body) = runtime.block_on(worker.handle(job.route));
            let _ = job.reply.send((status, body));
        }
    });
    tx
}

// ---------------------------------------------------------------------------
// Tiny HTTP server (GET only), same shape as SideJITServer's
// ---------------------------------------------------------------------------

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| pct_decode(v))
}

fn parse_route(path: &str, query: &str) -> Option<Route> {
    let trimmed = path.trim_matches('/');
    let segs: Vec<String> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').map(pct_decode).collect()
    };
    match segs.as_slice() {
        [] => Some(Route::Root),
        [a] if a == "ver" => Some(Route::Ver),
        [a] if a == "re" => Some(Route::Refresh),
        [a] if a == "scripts" => Some(Route::Scripts),
        [a, b] if a == "script" => Some(Route::SetScript(b.clone())),
        [u] => Some(Route::Apps {
            udid: u.clone(),
            all: false,
        }),
        [u, b] if b == "all_apps" => Some(Route::Apps {
            udid: u.clone(),
            all: true,
        }),
        [u, b] if b == "re" => Some(Route::AppsRefresh { udid: u.clone() }),
        [u, t] => Some(Route::Enable {
            udid: u.clone(),
            target: t.clone(),
            script: query_param(query, "script"),
            attach_running: query_param(query, "attach").is_some_and(|v| v != "0"),
        }),
        _ => None,
    }
}

async fn write_response(sock: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        511 => "Network Authentication Required",
        _ => "OK",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(response.as_bytes()).await?;
    sock.shutdown().await
}

async fn handle_conn(mut sock: TcpStream, tx: mpsc::Sender<Job>) -> io::Result<()> {
    let mut buf = vec![0u8; 8192];
    let mut n = 0;
    loop {
        let read = sock.read(&mut buf[n..]).await?;
        if read == 0 {
            break;
        }
        n += read;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") || n == buf.len() {
            break;
        }
    }
    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
    let line = request.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        return write_response(&mut sock, 405, &err_json("Only GET is supported")).await;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    // GET /scripts/<name>.js downloads the raw script (to import into LiveContainer).
    if let Some(raw) = path.strip_prefix("/scripts/") {
        let name = pct_decode(raw);
        return match find_script(&name) {
            Ok((file_name, source)) => {
                let file_name = if file_name.ends_with(".js") {
                    file_name
                } else {
                    format!("{file_name}.js")
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Disposition: attachment; filename=\"{file_name}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{source}",
                    source.len()
                );
                sock.write_all(response.as_bytes()).await?;
                sock.shutdown().await
            }
            Err(e) => write_response(&mut sock, 404, &err_json(&format!("{e:#}"))).await,
        };
    }
    let Some(route) = parse_route(path, query) else {
        return write_response(
            &mut sock,
            404,
            &err_json("Invalid path or could not find device!"),
        )
        .await;
    };

    println!("GET {target}");
    let (reply_tx, reply_rx) = oneshot::channel();
    if tx
        .send(Job {
            route,
            reply: reply_tx,
        })
        .is_err()
    {
        return write_response(&mut sock, 500, &err_json("worker stopped")).await;
    }
    let (status, body) = reply_rx
        .await
        .unwrap_or((500, err_json("worker dropped the request")));
    write_response(&mut sock, status, &body).await
}

fn local_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = parse_args();

    if cfg.pair {
        pair_mode(cfg.file.as_deref())?;
    } else if let Some(dir) = cfg.file.as_deref() {
        // -f without -p: copy the pairing file of the first connected device.
        let (_, ids) = run_tool("idevice_id", &["-l"])?;
        if let Some(udid) = ids.lines().next().map(str::trim).filter(|u| !u.is_empty()) {
            let src = PathBuf::from("/var/lib/lockdown").join(format!("{udid}.plist"));
            let dst = Path::new(dir).join(format!("{udid}.plist"));
            println!("Writing {}!", dst.display());
            fs::copy(&src, &dst).with_context(|| format!("copy {}", src.display()))?;
        }
    }

    device::set_device_ips(cfg.devices.iter().cloned().collect());

    // Fail early if the default script is missing.
    find_script(&cfg.script)?;

    let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();
    let verbose = cfg.verbose;
    let started = std::time::Instant::now();
    thread::spawn(move || {
        while let Ok(event) = ev_rx.recv() {
            match event {
                WorkerEvent::Log(message) => {
                    println!("[jit +{:.1}s] {message}", started.elapsed().as_secs_f32())
                }
                other => {
                    if verbose >= 2 {
                        println!("[event] {other:?}");
                    }
                }
            }
        }
    });

    let job_tx = spawn_worker(ev_tx, cfg.script.clone(), cfg.show_installed);

    let listener = TcpListener::bind(("0.0.0.0", cfg.port))
        .await
        .with_context(|| format!("bind port {}", cfg.port))?;
    println!("Server started on http://{}:{}", local_ip(), cfg.port);

    loop {
        let (sock, _) = listener.accept().await?;
        let tx = job_tx.clone();
        tokio::spawn(async move {
            let _ = handle_conn(sock, tx).await;
        });
    }
}
