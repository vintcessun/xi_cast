use std::{
    env, fs,
    io::{self, Read, Write},
    path::PathBuf,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};

use espflash::{
    connection::{Connection, ResetAfterOperation, ResetBeforeOperation},
    flasher::{FlashData, FlashSettings, Flasher},
    image_format::{ImageFormat, idf::IdfBootloaderFormat},
    target::{Chip, ProgressCallbacks},
};
use serialport::{SerialPortInfo, SerialPortType, UsbPortInfo};

const FIRMWARE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/xi_cast.elf"));
const PARTITIONS_CSV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/partitions.csv"));

const DEFAULT_CONNECT_BAUD: u32 = 115_200;
const FLASH_BAUD: u32 = 460_800;
const MONITOR_BAUD: u32 = 115_200;
const REOPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// 常见 ESP32-S3 / USB 转串口芯片 Vendor ID
const KNOWN_USB_VIDS: &[u16] = &[
    0x303a, // Espressif USB JTAG/serial debug unit
    0x10c4, // Silicon Labs CP210x
    0x1a86, // WCH CH340 / CH341 / CH9102
    0x0403, // FTDI
    0x067b, // Prolific PL2303
];

struct ConsoleProgress {
    addr: u32,
    total: usize,
    last_percent: Option<u32>,
}

impl ConsoleProgress {
    fn new() -> Self {
        Self {
            addr: 0,
            total: 0,
            last_percent: None,
        }
    }
}

impl ProgressCallbacks for ConsoleProgress {
    fn init(&mut self, addr: u32, total: usize) {
        self.addr = addr;
        self.total = total;
        self.last_percent = None;
        print!("  写入 0x{addr:08x} ({total} 字节)...   0%");
        let _ = io::stdout().flush();
    }

    fn update(&mut self, current: usize) {
        if self.total == 0 {
            return;
        }
        let percent = ((current.min(self.total) as u64) * 100 / self.total as u64) as u32;
        if self.last_percent == Some(percent) {
            return;
        }
        self.last_percent = Some(percent);
        print!(
            "\r  写入 0x{:08x} ({} 字节)... {:3}%",
            self.addr, self.total, percent
        );
        let _ = io::stdout().flush();
    }

    fn verifying(&mut self) {
        print!("\r  写入 0x{:08x} ({} 字节)... 校验中...", self.addr, self.total);
        let _ = io::stdout().flush();
    }

    fn finish(&mut self, skipped: bool) {
        if skipped {
            println!(
                "\r  跳过 0x{:08x} ({} 字节) — 内容未变化          ",
                self.addr, self.total
            );
        } else {
            println!(
                "\r  完成 0x{:08x} ({} 字节) — 100% ✓            ",
                self.addr, self.total
            );
        }
    }
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_temp_partitions() -> io::Result<TempFile> {
    let pid = std::process::id();
    let path = env::temp_dir().join(format!("xi_cast_partitions_{pid}.csv"));
    fs::write(&path, PARTITIONS_CSV)?;
    Ok(TempFile(path))
}

fn usb_info_of(port: &SerialPortInfo) -> UsbPortInfo {
    match &port.port_type {
        SerialPortType::UsbPort(info) => info.clone(),
        _ => UsbPortInfo {
            vid: 0,
            pid: 0,
            serial_number: None,
            manufacturer: None,
            product: None,
        },
    }
}

fn format_port_desc(port: &SerialPortInfo) -> String {
    match &port.port_type {
        SerialPortType::UsbPort(info) => {
            let product = info.product.as_deref().unwrap_or("USB 串口设备");
            format!(
                "{} (VID:{:04x} PID:{:04x} - {})",
                port.port_name, info.vid, info.pid, product
            )
        }
        SerialPortType::BluetoothPort => format!("{} (蓝牙串口)", port.port_name),
        SerialPortType::PciPort => format!("{} (PCI 串口)", port.port_name),
        SerialPortType::Unknown => format!("{} (未知类型)", port.port_name),
    }
}

fn find_candidate_ports(explicit_port: Option<&str>) -> Result<Vec<SerialPortInfo>, String> {
    let all_ports = serialport::available_ports().map_err(|e| format!("枚举串口失败: {e}"))?;

    if let Some(target) = explicit_port {
        let matched: Vec<_> = all_ports
            .into_iter()
            .filter(|p| p.port_name == target)
            .collect();
        if !matched.is_empty() {
            return Ok(matched);
        }
        // 允许直接传入未被枚举过滤到的路径（例如符号链接）
        return Ok(vec![SerialPortInfo {
            port_name: target.to_string(),
            port_type: SerialPortType::Unknown,
        }]);
    }

    if all_ports.is_empty() {
        return Err("没有检测到任何串口设备。\n\
                    请检查：\n\
                    1. ESP32-S3 是否已通过**能传数据的 USB 线**插到电脑上；\n\
                    2. Windows 设备管理器是否识别到 \"USB JTAG/serial debug unit\" 或 \"CH340\" / \"CP210x\"；\n\
                    3. Linux 用户是否已加入 dialout/uucp 组。"
            .to_string());
    }

    // 优先选已知开发板 VID 的 USB 串口
    let mut preferred: Vec<SerialPortInfo> = all_ports
        .iter()
        .filter(|p| match &p.port_type {
            SerialPortType::UsbPort(info) => KNOWN_USB_VIDS.contains(&info.vid),
            _ => false,
        })
        .cloned()
        .collect();

    if preferred.is_empty() {
        // 其次选任意 USB 串口
        preferred = all_ports
            .iter()
            .filter(|p| matches!(p.port_type, SerialPortType::UsbPort(_)))
            .cloned()
            .collect();
    }

    if preferred.is_empty() {
        let list = all_ports
            .iter()
            .map(|p| format!("  - {}", format_port_desc(p)))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "未发现疑似 ESP32-S3 的 USB 串口设备。当前系统可见串口：\n{list}"
        ));
    }

    // Espressif 原生 USB JTAG/Serial 优先
    preferred.sort_by_key(|p| match &p.port_type {
        SerialPortType::UsbPort(info) if info.vid == 0x303a => 0,
        SerialPortType::UsbPort(info) if KNOWN_USB_VIDS.contains(&info.vid) => 1,
        _ => 2,
    });

    Ok(preferred)
}

fn connect_esp32s3(candidates: &[SerialPortInfo]) -> Result<(String, Flasher), String> {
    let mut errors = Vec::new();

    for port_info in candidates {
        println!("正在尝试连接 {} ...", format_port_desc(port_info));
        let serial = match serialport::new(&port_info.port_name, DEFAULT_CONNECT_BAUD)
            .timeout(Duration::from_secs(3))
            .open_native()
        {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("{}: 打开串口失败 ({e})", port_info.port_name);
                println!("  ✗ {msg}");
                errors.push(msg);
                continue;
            }
        };

        let connection = Connection::new(
            serial,
            usb_info_of(port_info),
            ResetAfterOperation::HardReset,
            ResetBeforeOperation::DefaultReset,
            DEFAULT_CONNECT_BAUD,
        );

        match Flasher::connect(
            connection,
            true,
            true,
            false,
            Some(Chip::Esp32s3),
            Some(FLASH_BAUD),
        ) {
            Ok(flasher) => {
                return Ok((port_info.port_name.clone(), flasher));
            }
            Err(e) => {
                let msg = format!("{}: 连接 ESP32-S3 失败 ({e})", port_info.port_name);
                println!("  ✗ {msg}");
                errors.push(msg);
            }
        }
    }

    Err(format!(
        "未能成功连接到任何 ESP32-S3 设备：\n{}\n\n\
         提示：如果是第一次烧录或串口一直连不上，请按住板子上的 BOOT 键，点按一下 RST 键后再重试。",
        errors
            .iter()
            .map(|e| format!("  - {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// 去掉 esp-println 输出的 ANSI 颜色控制序列，避免匹配关键字被颜色码打断。
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_wifi_connected_line(clean: &str) -> bool {
    clean.contains("拿到 IP:")
}

fn is_update_done_line(clean: &str) -> bool {
    clean.contains("等电视的空当里补了")
        || clean.contains("节目表已经是最新的了")
        || clean.contains("历史节目补齐")
        || (clean.contains("新增 ") && clean.contains("条节目，现在一共"))
        || clean.contains("投第 ")
}

fn open_monitor_port(port_name: &str) -> Result<Box<dyn serialport::SerialPort>, String> {
    let deadline = Instant::now() + REOPEN_TIMEOUT;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match serialport::new(port_name, MONITOR_BAUD)
            .timeout(Duration::from_millis(200))
            .open()
        {
            Ok(port) => return Ok(port),
            Err(e) => {
                last_err = e.to_string();
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
    Err(format!("重新打开串口 {port_name} 监听日志失败: {last_err}"))
}

fn monitor_until_ready(port_name: &str) -> Result<(), String> {
    println!();
    println!("========================================");
    println!("  开始显示设备日志（{port_name} @ {MONITOR_BAUD}）");
    println!("  等待：1) 连接 WiFi 拿到 IP  2) 节目表更新成功");
    println!("========================================");
    println!();

    let mut port = open_monitor_port(port_name)?;
    let mut read_buf = [0u8; 1024];
    let mut line_buf: Vec<u8> = Vec::with_capacity(512);
    let mut wifi_ready = false;
    let mut update_done = false;

    loop {
        match port.read(&mut read_buf) {
            Ok(0) => continue,
            Ok(n) => {
                for &b in &read_buf[..n] {
                    if b == b'\n' {
                        let raw = String::from_utf8_lossy(&line_buf);
                        let line = raw.trim_end_matches('\r');
                        println!("{line}");
                        let _ = io::stdout().flush();

                        let clean = strip_ansi(line);
                        if !wifi_ready && is_wifi_connected_line(&clean) {
                            wifi_ready = true;
                            if update_done {
                                println!();
                                println!("========================================");
                                println!("✓ 已连接 WiFi 并完成更新，可以安全结束！");
                                println!("========================================");
                                return Ok(());
                            }
                            println!(">>> [状态] WiFi 已连接并拿到 IP，继续等待节目表更新成功...");
                            let _ = io::stdout().flush();
                        }
                        if is_update_done_line(&clean) {
                            update_done = true;
                            if wifi_ready {
                                println!();
                                println!("========================================");
                                println!("✓ 已连接 WiFi 并完成更新，可以安全结束！");
                                println!("========================================");
                                return Ok(());
                            }
                            println!(">>> [状态] 检测到更新完成日志，仍在等待确认 WiFi 已拿到 IP...");
                            let _ = io::stdout().flush();
                        }

                        line_buf.clear();
                    } else {
                        line_buf.push(b);
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::TimedOut => {
                continue;
            }
            Err(e) => {
                println!("\n[提示] 串口读取中断 ({e})，尝试重新连接 {port_name}...");
                let _ = io::stdout().flush();
                port = open_monitor_port(port_name)?;
            }
        }
    }
}

fn run(explicit_port: Option<&str>, monitor: bool) -> Result<(), String> {
    println!("========================================");
    println!("  xi_cast 自动烧录工具 (ESP32-S3)");
    println!("  内置固件大小: {} 字节", FIRMWARE_ELF.len());
    println!("  内置分区表:   {} 字节", PARTITIONS_CSV.len());
    println!("========================================");
    println!();

    let candidates = find_candidate_ports(explicit_port)?;
    println!("发现 {} 个候选串口：", candidates.len());
    for port in &candidates {
        println!("  - {}", format_port_desc(port));
    }
    println!();

    let (port_name, mut flasher) = connect_esp32s3(&candidates)?;
    let info = flasher
        .device_info()
        .map_err(|e| format!("读取芯片信息失败: {e}"))?;

    println!();
    println!("已连接到目标设备: {port_name}");
    println!("  芯片型号: {:?}", info.chip);
    println!("  晶振频率: {:?}", info.crystal_frequency);
    println!("  Flash 大小: {:?}", info.flash_size);
    if let Some(mac) = &info.mac_address {
        println!("  MAC 地址: {mac}");
    }
    println!();

    let flash_settings = FlashSettings::new(None, Some(info.flash_size), None);
    let flash_data = FlashData::new(
        flash_settings,
        0,
        None,
        info.chip,
        info.crystal_frequency,
    );

    let temp_part =
        write_temp_partitions().map_err(|e| format!("写入临时分区表失败: {e}"))?;

    let image = IdfBootloaderFormat::new(
        FIRMWARE_ELF,
        &flash_data,
        Some(&temp_part.0),
        None,
        None,
        None,
    )
    .map_err(|e| format!("解析内置固件镜像失败: {e}"))?;

    println!("开始烧录固件（校验已开启，完成后自动重启）...");
    let mut progress = ConsoleProgress::new();
    flasher
        .load_image_to_flash(&mut progress, ImageFormat::EspIdf(image))
        .map_err(|e| format!("烧录失败: {e}"))?;

    println!();
    println!("✓ 烧录成功！ESP32-S3 已自动硬复位启动。");

    // 释放烧录连接，重新打开串口监听启动日志
    drop(flasher);

    if monitor {
        monitor_until_ready(&port_name)?;
    }
    Ok(())
}

fn pause() {
    print!("\n按回车键退出...");
    let _ = io::stdout().flush();
    let mut buf = String::new();
    let _ = io::stdin().read_line(&mut buf);
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut explicit_port: Option<String> = None;
    let mut no_pause = false;
    let mut monitor = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" if i + 1 < args.len() => {
                explicit_port = Some(args[i + 1].clone());
                i += 2;
            }
            "--no-pause" => {
                no_pause = true;
                i += 1;
            }
            "--no-monitor" => {
                monitor = false;
                i += 1;
            }
            "--help" | "-h" => {
                println!("用法: xi-cast-flasher [--port <串口>] [--no-monitor] [--no-pause]");
                println!(
                    "不带参数直接运行（双击）会自动寻找 ESP32-S3、烧录并显示日志，直到连接 WiFi 且更新成功后结束。"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("未知参数: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    let result = run(explicit_port.as_deref(), monitor);
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("\n[错误] {err}");
            ExitCode::FAILURE
        }
    };

    if !no_pause {
        pause();
    }
    code
}
