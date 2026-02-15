////////////////////////////////////////////////////////////////////
// CP/M Sector Server for RetroShield Z80
//
// Serves CP/M disk image files (A.DSK, B.DSK, etc.) and system
// files (boot.bin, CPM.SYS) over TCP to an Arduino Giga R1 WiFi
// running the RetroShield Z80 CP/M port.
//
// Protocol mirrors the SD card I/O ports (0x10-0x19) from the
// Z80 BIOS, so the Arduino-side changes are minimal.
//
// The server handles multiple connections gracefully:
//   - Each client runs in its own thread
//   - Read timeouts detect stale/dead connections
//   - New connections are accepted immediately even if an old
//     client is still connected (or hung)
//   - SO_REUSEADDR allows quick server restarts
//
// Usage:
//   sector_server [directory] [port]
//
// Default: serve current directory on port 9000
//
// Copyright (c) 2026 Alex Jokela, tinycomputers.io
// MIT License
////////////////////////////////////////////////////////////////////

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write, Seek, SeekFrom};
use std::net::{TcpListener, TcpStream, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use socket2::{Socket, Domain, Type, Protocol};

// Commands - match the SD I/O port protocol from bios.asm
const CMD_OPEN_READ: u8 = 0x01;
const CMD_CREATE: u8 = 0x02;
const CMD_OPEN_APPEND: u8 = 0x03;
const CMD_SEEK_START: u8 = 0x04;
const CMD_CLOSE: u8 = 0x05;
const CMD_DIR: u8 = 0x06;
const CMD_OPEN_RW: u8 = 0x07;
const CMD_SEEK: u8 = 0x08;
const CMD_READ_BLOCK: u8 = 0x10;
const CMD_WRITE_BLOCK: u8 = 0x11;

// Status
const STATUS_OK: u8 = 0x00;
const STATUS_ERROR: u8 = 0x01;

// CP/M sector size
const BLOCK_SIZE: usize = 128;

// Read timeout for detecting dead connections (seconds)
const READ_TIMEOUT_SECS: u64 = 30;

struct SessionStats {
    connected_at: Instant,
    sectors_read: u64,
    sectors_written: u64,
    bytes_read: u64,
    bytes_written: u64,
    commands: u64,
    errors: u64,
    files_opened: u64,
    seeks: u64,
}

impl SessionStats {
    fn new() -> Self {
        SessionStats {
            connected_at: Instant::now(),
            sectors_read: 0,
            sectors_written: 0,
            bytes_read: 0,
            bytes_written: 0,
            commands: 0,
            errors: 0,
            files_opened: 0,
            seeks: 0,
        }
    }

    fn print_summary(&self, peer: &str) {
        let elapsed = self.connected_at.elapsed();
        let secs = elapsed.as_secs();
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;

        println!();
        println!("    Session Summary ({})", peer);
        println!("    ---------------");
        println!("    Duration:        {:02}:{:02}:{:02}", h, m, s);
        println!("    Commands:        {}", self.commands);
        println!("    Files opened:    {}", self.files_opened);
        println!("    Seeks:           {}", self.seeks);
        println!("    Sectors read:    {}", self.sectors_read);
        println!("    Sectors written: {}", self.sectors_written);
        println!("    Bytes read:      {} ({})", self.bytes_read, format_bytes(self.bytes_read));
        println!("    Bytes written:   {} ({})", self.bytes_written, format_bytes(self.bytes_written));
        println!("    Errors:          {}", self.errors);
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();

    let dir = args.get(1).map(|s| s.as_str()).unwrap_or(".");
    let port: u16 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(9000);

    let base_dir = PathBuf::from(dir).canonicalize().unwrap_or_else(|_| {
        eprintln!("Error: cannot resolve path '{}'", dir);
        std::process::exit(1);
    });

    if !base_dir.is_dir() {
        eprintln!("Error: '{}' is not a directory", base_dir.display());
        std::process::exit(1);
    }

    // List available files
    println!("CP/M Sector Server");
    println!("==================");
    println!("Directory: {}", base_dir.display());
    println!();
    print_available_files(&base_dir);
    println!();

    // Create socket with SO_REUSEADDR set BEFORE bind so we can
    // restart the server immediately without "address already in use"
    let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().unwrap();
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
        .unwrap_or_else(|e| {
            eprintln!("Error: cannot create socket: {}", e);
            std::process::exit(1);
        });
    socket.set_reuse_address(true).ok();
    socket.bind(&addr.into()).unwrap_or_else(|e| {
        eprintln!("Error: cannot bind to {}: {}", addr, e);
        std::process::exit(1);
    });
    socket.listen(4).unwrap_or_else(|e| {
        eprintln!("Error: listen failed: {}", e);
        std::process::exit(1);
    });
    let listener: TcpListener = socket.into();

    println!("Listening on port {}", port);
    println!("Read timeout: {}s per command", READ_TIMEOUT_SECS);
    println!("Waiting for connections...");
    println!();

    let base_dir = Arc::new(base_dir);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                println!("[+] Client connected: {}", peer);
                let base_dir = Arc::clone(&base_dir);
                thread::spawn(move || {
                    handle_client(stream, &base_dir);
                    println!("[-] Client disconnected: {}", peer);
                    println!();
                });
            }
            Err(e) => eprintln!("[!] Accept error: {}", e),
        }
    }
}

fn print_available_files(dir: &Path) {
    println!("Files:");
    if let Ok(entries) = fs::read_dir(dir) {
        let mut files: Vec<(String, u64)> = entries
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                if meta.is_file() {
                    Some((e.file_name().to_string_lossy().into_owned(), meta.len()))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, size) in &files {
            println!("  {:20} {:>10} bytes", name, size);
        }
        if files.is_empty() {
            println!("  (none)");
        }
    }
}

/// Read exactly `len` bytes from stream, respecting the read timeout.
/// Returns Err on timeout, disconnect, or any other read failure.
fn read_exact_with_timeout(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<()> {
    stream.read_exact(buf)
}

fn handle_client(mut stream: TcpStream, base_dir: &Path) {
    let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();

    // Disable Nagle for lower latency on small packets
    stream.set_nodelay(true).ok();

    // Set read timeout so we don't block forever on dead connections
    stream.set_read_timeout(Some(Duration::from_secs(READ_TIMEOUT_SECS))).ok();

    // Set write timeout too
    stream.set_write_timeout(Some(Duration::from_secs(READ_TIMEOUT_SECS))).ok();

    let mut current_file: Option<File> = None;
    let mut cmd_buf = [0u8; 1];
    let mut stats = SessionStats::new();

    loop {
        // Wait for next command — this is where we spend most time idle.
        // Use a longer timeout for the idle wait since the RetroShield
        // might go long periods between disk operations.
        stream.set_read_timeout(Some(Duration::from_secs(300))).ok();
        match read_exact_with_timeout(&mut stream, &mut cmd_buf) {
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::TimedOut
                       || e.kind() == io::ErrorKind::WouldBlock => {
                println!("    [{}] Idle timeout ({}s), disconnecting", peer, 300);
                break;
            }
            Err(_) => break, // Connection closed or error
        }
        // Restore shorter timeout for mid-command reads
        stream.set_read_timeout(Some(Duration::from_secs(READ_TIMEOUT_SECS))).ok();

        stats.commands += 1;

        match cmd_buf[0] {
            CMD_OPEN_READ => {
                let filename = match read_filename(&mut stream) {
                    Some(f) => f,
                    None => break,
                };
                if let Some(safe) = sanitize_filename(&filename) {
                    let path = base_dir.join(&safe);
                    println!("    OPEN_READ  {}", safe);
                    drop(current_file.take());
                    match File::open(&path) {
                        Ok(f) => {
                            current_file = Some(f);
                            stats.files_opened += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(e) => {
                            eprintln!("    ERROR: {}", e);
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    eprintln!("    REJECTED: bad filename '{}'", filename);
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_CREATE => {
                let filename = match read_filename(&mut stream) {
                    Some(f) => f,
                    None => break,
                };
                if let Some(safe) = sanitize_filename(&filename) {
                    let path = base_dir.join(&safe);
                    println!("    CREATE     {}", safe);
                    drop(current_file.take());
                    match File::create(&path) {
                        Ok(f) => {
                            current_file = Some(f);
                            stats.files_opened += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(e) => {
                            eprintln!("    ERROR: {}", e);
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    eprintln!("    REJECTED: bad filename '{}'", filename);
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_OPEN_APPEND => {
                let filename = match read_filename(&mut stream) {
                    Some(f) => f,
                    None => break,
                };
                if let Some(safe) = sanitize_filename(&filename) {
                    let path = base_dir.join(&safe);
                    println!("    OPEN_APPEND {}", safe);
                    drop(current_file.take());
                    match OpenOptions::new().append(true).open(&path) {
                        Ok(f) => {
                            current_file = Some(f);
                            stats.files_opened += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(e) => {
                            eprintln!("    ERROR: {}", e);
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    eprintln!("    REJECTED: bad filename '{}'", filename);
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_SEEK_START => {
                println!("    SEEK_START");
                if let Some(ref mut f) = current_file {
                    match f.seek(SeekFrom::Start(0)) {
                        Ok(_) => {
                            stats.seeks += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(_) => {
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_CLOSE => {
                println!("    CLOSE");
                drop(current_file.take());
                send_status(&mut stream, STATUS_OK);
            }

            CMD_DIR => {
                println!("    DIR");
                let mut listing = String::new();
                if let Ok(entries) = fs::read_dir(base_dir) {
                    for entry in entries.flatten() {
                        if let Some(name) = entry.file_name().to_str() {
                            if name != "." && name != ".." {
                                listing.push_str(name);
                                listing.push_str("\r\n");
                            }
                        }
                    }
                }
                send_status(&mut stream, STATUS_OK);
                stream.write_all(listing.as_bytes()).ok();
                stream.write_all(&[0]).ok(); // null terminator
            }

            CMD_OPEN_RW => {
                let filename = match read_filename(&mut stream) {
                    Some(f) => f,
                    None => break,
                };
                if let Some(safe) = sanitize_filename(&filename) {
                    let path = base_dir.join(&safe);
                    println!("    OPEN_RW    {}", safe);
                    drop(current_file.take());
                    match OpenOptions::new().read(true).write(true).open(&path) {
                        Ok(f) => {
                            current_file = Some(f);
                            stats.files_opened += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(_) => {
                            // File doesn't exist — try creating it
                            match OpenOptions::new()
                                .read(true)
                                .write(true)
                                .create(true)
                                .open(&path)
                            {
                                Ok(f) => {
                                    current_file = Some(f);
                                    stats.files_opened += 1;
                                    send_status(&mut stream, STATUS_OK);
                                }
                                Err(e) => {
                                    eprintln!("    ERROR: {}", e);
                                    stats.errors += 1;
                                    send_status(&mut stream, STATUS_ERROR);
                                }
                            }
                        }
                    }
                } else {
                    eprintln!("    REJECTED: bad filename '{}'", filename);
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_SEEK => {
                let mut pos_buf = [0u8; 3];
                if read_exact_with_timeout(&mut stream, &mut pos_buf).is_err() {
                    break;
                }
                let pos = pos_buf[0] as u64
                    | ((pos_buf[1] as u64) << 8)
                    | ((pos_buf[2] as u64) << 16);
                println!("    SEEK       offset={}", pos);
                if let Some(ref mut f) = current_file {
                    match f.seek(SeekFrom::Start(pos)) {
                        Ok(_) => {
                            stats.seeks += 1;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(_) => {
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            CMD_READ_BLOCK => {
                if let Some(ref mut f) = current_file {
                    let mut buf = [0u8; BLOCK_SIZE];
                    let n = f.read(&mut buf).unwrap_or(0);
                    // Zero-fill remainder (matches SD card behavior)
                    for b in buf[n..].iter_mut() {
                        *b = 0;
                    }
                    stats.sectors_read += 1;
                    stats.bytes_read += BLOCK_SIZE as u64;
                    send_status(&mut stream, STATUS_OK);
                    stream.write_all(&buf).ok();
                } else {
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                    stream.write_all(&[0u8; BLOCK_SIZE]).ok();
                }
            }

            CMD_WRITE_BLOCK => {
                let mut buf = [0u8; BLOCK_SIZE];
                if read_exact_with_timeout(&mut stream, &mut buf).is_err() {
                    break;
                }
                if let Some(ref mut f) = current_file {
                    match f.write_all(&buf) {
                        Ok(_) => {
                            f.flush().ok();
                            stats.sectors_written += 1;
                            stats.bytes_written += BLOCK_SIZE as u64;
                            send_status(&mut stream, STATUS_OK);
                        }
                        Err(_) => {
                            stats.errors += 1;
                            send_status(&mut stream, STATUS_ERROR);
                        }
                    }
                } else {
                    stats.errors += 1;
                    send_status(&mut stream, STATUS_ERROR);
                }
            }

            other => {
                eprintln!("    UNKNOWN CMD: 0x{:02X}", other);
                stats.errors += 1;
                send_status(&mut stream, STATUS_ERROR);
            }
        }
    }

    stats.print_summary(&peer);
}

/// Read a null-terminated filename from the stream.
/// Returns None if the connection is broken.
fn read_filename(stream: &mut TcpStream) -> Option<String> {
    let mut s = String::new();
    let mut buf = [0u8; 1];
    loop {
        match stream.read_exact(&mut buf) {
            Ok(_) => {
                if buf[0] == 0 {
                    break;
                }
                s.push(buf[0] as char);
                if s.len() > 256 {
                    // Filename too long — probably garbage
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    Some(s)
}

/// Sanitize a filename: reject paths with directory components or traversal.
/// Returns None if the filename is unsafe.
fn sanitize_filename(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    // Reject any path separators or traversal
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    // Only allow simple filenames (letters, digits, dots, underscores, hyphens)
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        Some(name.to_string())
    } else {
        None
    }
}

fn send_status(stream: &mut TcpStream, status: u8) {
    stream.write_all(&[status]).ok();
}
