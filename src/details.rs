//! Plain-text rendering of MeshCentral's device details (the web UI's Details
//! tab / `meshctrl deviceinfo`), from the server's stored `getsysinfo` and
//! `getnetworkinfo` replies. Only a fixed set of fields is printed, so BitLocker
//! recovery keys, which the server includes for admin accounts, never appear.

use crate::mesh::Node;
use serde_json::Value;
use std::fmt::Write;

const AGENTS: &[&str] = &[
    "Unknown",
    "Windows 32bit console",
    "Windows 64bit console",
    "Windows 32bit service",
    "Windows 64bit service",
    "Linux 32bit",
    "Linux 64bit",
    "MIPS",
    "XENx86",
    "Android",
    "Linux ARM",
    "macOS x86-32bit",
    "Android x86",
    "PogoPlug ARM",
    "Android",
    "Linux Poky x86-32bit",
    "macOS x86-64bit",
    "ChromeOS",
    "Linux Poky x86-64bit",
    "Linux NoKVM x86-32bit",
    "Linux NoKVM x86-64bit",
    "Windows MinCore console",
    "Windows MinCore service",
    "NodeJS",
    "ARM-Linaro",
    "ARMv6l / ARMv7l",
    "ARMv8 64bit",
    "ARMv6l / ARMv7l / NoKVM",
    "MIPS24KC (OpenWRT)",
    "Apple Silicon",
    "FreeBSD x86-64",
    "Unknown",
    "Linux ARM 64 bit",
    "Alpine Linux x86 64 Bit (MUSL)",
    "Assistant (Windows)",
    "Armada370 - ARM32/HF (libc/2.26)",
    "OpenWRT x86-64",
    "OpenBSD x86-64",
    "Unknown",
    "Unknown",
    "MIPSEL24KC (OpenWRT)",
    "ARMADA/CORTEX-A53/MUSL (OpenWRT)",
    "Windows ARM 64bit console",
    "Windows ARM 64bit service",
    "ARMVIRT32 (OpenWRT)",
    "RISC-V x86-64",
];

/// A string or number as text; anything else (null, objects, empty strings) as `None`.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "Yes" } else { "No" }.to_string()),
        _ => None,
    }
}

fn row(out: &mut String, key: &str, v: Option<String>) {
    if let Some(v) = v {
        let _ = writeln!(out, "  {key}: {v}");
    }
}

fn head(out: &mut String, title: &str) {
    let _ = writeln!(out, "\n--- {title} ---");
}

/// "2026-11-27 11:33:01 UTC" from milliseconds since the epoch.
fn fmt_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from a day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn when(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_i64().map(fmt_utc),
        other => text(other),
    }
}

fn mib(bytes: &Value) -> Option<String> {
    let n = bytes
        .as_f64()
        .or_else(|| bytes.as_str().and_then(|s| s.parse().ok()))?;
    Some(format!("{} MB", (n / 1024.0 / 1024.0).round() as i64))
}

/// Render the details. `fallback` supplies the basics when the server holds no
/// hardware inventory for the device yet.
pub fn render(sys: Option<&Value>, net: Option<&Value>, fallback: Option<&Node>) -> String {
    let mut out = String::new();
    let node = sys.map(|s| &s["node"]).filter(|n| n.is_object());

    head(&mut out, "General");
    match node {
        Some(n) => {
            row(&mut out, "Name", text(&n["name"]));
            row(&mut out, "Computer name", text(&n["rname"]));
            row(&mut out, "Hostname", text(&n["host"]));
            row(&mut out, "IP address", text(&n["ip"]));
            row(&mut out, "Description", text(&n["desc"]));
            if let Some(t) = n["tags"].as_array() {
                row(
                    &mut out,
                    "Tags",
                    Some(t.iter().filter_map(text).collect::<Vec<_>>().join(", "))
                        .filter(|s| !s.is_empty()),
                );
            }
            if let Some(av) = n["av"].as_array() {
                for a in av {
                    if let Some(p) = text(&a["product"]) {
                        let flag = |k: &str, yes: &str, no: &str| match a[k].as_bool() {
                            Some(true) => format!(", {yes}"),
                            Some(false) => format!(", {no}"),
                            None => String::new(),
                        };
                        row(
                            &mut out,
                            "Antivirus",
                            Some(format!(
                                "{p}{}{}",
                                flag("updated", "updated", "not updated"),
                                flag("enabled", "enabled", "disabled")
                            )),
                        );
                    }
                }
            }
            if let Some(pr) = n["pr"].as_array() {
                row(
                    &mut out,
                    "Pending reboot",
                    Some(pr.iter().filter_map(text).collect::<Vec<_>>().join(", "))
                        .filter(|s| !s.is_empty()),
                );
            }
            for (label, key) in [
                ("Windows Defender", "defender"),
                ("Windows Security Center", "wsc"),
                ("Linux Security Center", "lsc"),
            ] {
                if n[key].is_object() {
                    row(&mut out, label, Some(n[key].to_string()));
                }
            }
        }
        None => {
            if let Some(f) = fallback {
                row(&mut out, "Name", Some(f.name.clone()));
                row(
                    &mut out,
                    "Operating system",
                    Some(f.os.clone()).filter(|s| !s.is_empty()),
                );
            }
        }
    }

    head(&mut out, "Operating system");
    let hw = sys.map(|s| &s["hardware"]).filter(|h| h.is_object());
    row(
        &mut out,
        "Version",
        node.and_then(|n| text(&n["osdesc"]))
            .or_else(|| fallback.map(|f| f.os.clone()).filter(|s| !s.is_empty())),
    );
    if let Some(hw) = hw {
        row(
            &mut out,
            "Architecture",
            text(&hw["windows"]["osinfo"]["OSArchitecture"]).or_else(|| text(&hw["linux"]["arch"])),
        );
        row(
            &mut out,
            "Kernel release",
            text(&hw["linux"]["kernel_release"]),
        );
        row(&mut out, "Kernel build", text(&hw["linux"]["kernel_build"]));
    }

    head(&mut out, "Mesh agent");
    if let Some(n) = node {
        if let Some(id) = n["agent"]["id"].as_u64() {
            let name = AGENTS.get(id as usize).copied().unwrap_or("Unknown");
            let ver = n["agent"]["ver"]
                .as_u64()
                .filter(|v| *v != 0)
                .map(|v| format!(" v{v}"))
                .unwrap_or_default();
            row(&mut out, "Agent", Some(format!("{name}{ver}")));
        }
        if let Some(conn) = n["conn"].as_u64() {
            row(
                &mut out,
                "Status",
                Some(
                    if conn & 1 != 0 {
                        "Connected now"
                    } else {
                        "Offline"
                    }
                    .to_string(),
                ),
            );
        }
        row(&mut out, "Tag", text(&n["agent"]["tag"]));
    } else if let Some(f) = fallback {
        row(
            &mut out,
            "Status",
            Some(if f.online { "Connected now" } else { "Offline" }.to_string()),
        );
    }

    // Networking: the newer per-adapter format, else the older one.
    if let Some(net) = net {
        head(&mut out, "Networking");
        if let Some(adapters) = net["netif2"].as_object() {
            for (name, layers) in adapters {
                let Some(layers) = layers.as_array().filter(|l| !l.is_empty()) else {
                    continue;
                };
                let mac = text(&layers[0]["mac"]);
                if mac.as_deref().is_some_and(|m| m.starts_with("00:00:00:00")) {
                    continue;
                }
                let _ = writeln!(
                    out,
                    "  {name}{}",
                    text(&layers[0]["fqdn"])
                        .map(|f| format!(", {f}"))
                        .unwrap_or_default()
                );
                row(
                    &mut out,
                    "  MAC",
                    mac.map(|m| match text(&layers[0]["gatewaymac"]) {
                        Some(g) => format!("{m}, gateway MAC {g}"),
                        None => m,
                    }),
                );
                for l in layers {
                    let (Some(fam), Some(addr)) = (text(&l["family"]), text(&l["address"])) else {
                        continue;
                    };
                    let mut s = addr;
                    if let Some(m) = text(&l["netmask"]) {
                        s.push_str(&format!(", mask {m}"));
                    }
                    if let Some(g) = text(&l["gateway"]) {
                        s.push_str(&format!(", gateway {g}"));
                    }
                    row(&mut out, &format!("  {fam}"), Some(s));
                }
            }
        } else if let Some(adapters) = net["netif"].as_array() {
            for a in adapters {
                let _ = writeln!(out, "  {}", text(&a["name"]).unwrap_or_default());
                row(&mut out, "  MAC", text(&a["mac"]));
                row(
                    &mut out,
                    "  IPv4",
                    text(&a["v4addr"]).filter(|v| v != "0.0.0.0"),
                );
                row(&mut out, "  Mask", text(&a["v4mask"]));
                row(&mut out, "  Gateway", text(&a["v4gateway"]));
            }
        }
        row(&mut out, "Network info updated", when(&net["updateTime"]));
    }

    if let Some(i) = hw.map(|h| &h["identifiers"]).filter(|i| i.is_object()) {
        head(&mut out, "BIOS");
        row(&mut out, "Vendor", text(&i["bios_vendor"]));
        row(&mut out, "Version", text(&i["bios_version"]));
        row(&mut out, "Serial", text(&i["bios_serial"]));
        row(&mut out, "Mode", text(&i["bios_mode"]));
        head(&mut out, "System");
        row(&mut out, "Manufacturer", text(&i["chassis_manufacturer"]));
        row(&mut out, "Product", text(&i["product_name"]));
        row(&mut out, "Serial", text(&i["chassis_serial"]));
        row(&mut out, "Asset tag", text(&i["chassis_assettag"]));
        head(&mut out, "Motherboard, CPU, GPU");
        row(&mut out, "Board vendor", text(&i["board_vendor"]));
        row(&mut out, "Board", text(&i["board_name"]));
        row(&mut out, "Board serial", text(&i["board_serial"]));
        row(&mut out, "Board version", text(&i["board_version"]));
        row(&mut out, "UUID", text(&i["product_uuid"]));
        row(&mut out, "CPU", text(&i["cpu_name"]));
        if let Some(g) = i["gpu_name"].as_array() {
            for (n, gpu) in g.iter().enumerate() {
                row(&mut out, &format!("GPU {}", n + 1), text(gpu));
            }
        }
    }

    if let Some(hw) = hw {
        let tpm = &hw["tpm"];
        if tpm.is_object() {
            head(&mut out, "TPM");
            row(&mut out, "Spec version", text(&tpm["SpecVersion"]));
            row(&mut out, "Manufacturer ID", text(&tpm["ManufacturerId"]));
            row(&mut out, "Version", text(&tpm["ManufacturerVersion"]));
            row(&mut out, "Activated", text(&tpm["IsActivated"]));
            row(&mut out, "Enabled", text(&tpm["IsEnabled"]));
            row(&mut out, "Owned", text(&tpm["IsOwned"]));
        }

        if let Some(mem) = hw["windows"]["memory"].as_array() {
            head(&mut out, "Memory");
            let mut mem: Vec<&Value> = mem.iter().collect();
            mem.sort_by_key(|m| text(&m["BankLabel"]).unwrap_or_default());
            for m in mem {
                let slot = text(&m["BankLabel"])
                    .or_else(|| text(&m["DeviceLocator"]))
                    .unwrap_or_else(|| "Unknown".into());
                let mut s = mib(&m["Capacity"]).unwrap_or_default();
                if let Some(sp) = text(&m["Speed"]) {
                    s.push_str(&format!(", {sp} MHz"));
                }
                if let Some(p) = text(&m["PartNumber"]) {
                    let maker = text(&m["Manufacturer"])
                        .filter(|x| x != "Undefined")
                        .map(|x| format!("{x} "))
                        .unwrap_or_default();
                    s.push_str(&format!(" ({maker}{p})"));
                }
                row(&mut out, &slot, Some(s));
            }
        }

        if let Some(disks) = hw["identifiers"]["storage_devices"].as_array() {
            head(&mut out, "Storage");
            let mut disks: Vec<&Value> = disks.iter().collect();
            disks.sort_by_key(|d| text(&d["Caption"]).unwrap_or_default());
            for d in disks {
                let name = text(&d["Caption"])
                    .or_else(|| text(&d["Model"]))
                    .unwrap_or_else(|| "Unknown".into());
                let size = mib(&d["Size"])
                    .or_else(|| text(&d["Size"]))
                    .unwrap_or_default();
                let model = text(&d["Model"])
                    .filter(|m| Some(m) != text(&d["Caption"]).as_ref())
                    .map(|m| format!(", {m}"))
                    .unwrap_or_default();
                row(&mut out, &name, Some(format!("{size}{model}")));
            }
        }

        if let Some(vols) = hw["windows"]["volumes"].as_object() {
            head(&mut out, "Volumes");
            for (letter, v) in vols {
                let Some(v) = v.as_object() else { continue };
                let code = |k: &str, names: &[&str]| {
                    v.get(k).and_then(Value::as_u64).map(|c| {
                        names
                            .get(c as usize)
                            .copied()
                            .unwrap_or("Unknown")
                            .to_string()
                    })
                };
                let gb = |k: &str| {
                    v.get(k)
                        .and_then(Value::as_f64)
                        .map(|b| format!("{:.1} GB", b / 1e9))
                };
                let mut fields = Vec::new();
                if let Some(n) = v.get("name").and_then(text) {
                    fields.push(n);
                }
                fields.extend(code(
                    "dType",
                    &[
                        "Unknown",
                        "No root directory",
                        "Removable disk",
                        "Local disk",
                        "Network drive",
                        "Compact disc",
                        "RAM disk",
                    ],
                ));
                fields.extend(v.get("type").and_then(text));
                if let Some(size) = gb("size") {
                    fields.push(format!("{size} total"));
                }
                if let Some(free) = gb("sizeremaining") {
                    fields.push(format!("{free} free"));
                }
                if let Some(s) = code(
                    "volumeStatus",
                    &[
                        "Fully decrypted",
                        "Fully encrypted",
                        "Encryption in progress",
                        "Decryption in progress",
                        "Encryption paused",
                        "Decryption paused",
                    ],
                ) {
                    fields.push(format!("BitLocker: {s}"));
                }
                if let Some(p) = code(
                    "protectionStatus",
                    &["Protection off", "Protection on", "Locked"],
                ) {
                    fields.push(p);
                }
                if let Some(m) = code(
                    "encryptionMethod",
                    &[
                        "",
                        "AES-128 with diffuser",
                        "AES-256 with diffuser",
                        "AES-128",
                        "AES-256",
                        "Hardware encryption",
                        "XTS-AES-128",
                        "XTS-AES-256",
                    ],
                )
                .filter(|m| !m.is_empty())
                {
                    fields.push(m);
                }
                row(&mut out, letter, Some(fields.join(", ")));
            }
        }
    }

    out.trim_start().to_string()
}
