// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The built-in demo port: a simulated Linux board on a serial console.
//!
//! Someone who has no board at hand, App Review among them, still has to see
//! what devserial does. The demo port is opened like any other port and
//! captured like any other port, but nothing is attached to it: a task plays
//! the board. It boots, logs a few kernel and service messages, asks for a
//! login and then answers a small shell, with colours, a prompt that waits on
//! an open line and a warning now and then that the filter can find.
//!
//! It has no control lines. DTR, RTS, BREAK and the reset macros are refused
//! with an error that says so; a new baud rate is taken without effect.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

/// The name under which the demo port is offered and opened.
pub const DEMO_PORT: &str = "demo";

/// Whether `port` names the built-in demo.
#[must_use]
pub fn is_demo(port: &str) -> bool {
    port == DEMO_PORT
}

/// What the interface calls the demo port. Its name, `demo`, reads like one
/// more device in a list of ports, which hid the demo from the people it is
/// for.
pub const DEMO_TITLE: &str = "Demo board";

/// The line above the first login prompt. Any name and password are accepted.
const LOGIN_HINT: &str = "Any name and password work.";

/// One line on what the demo is, for the places that offer it.
pub const DEMO_SUMMARY: &str = "A simulated Linux board inside devserial: it boots, \
     takes any login and answers a small shell. No device and no computer needed.";

/// The name the interface shows for `port`.
#[must_use]
pub fn shown_name(port: &str) -> &str {
    if is_demo(port) { DEMO_TITLE } else { port }
}

/// The ports a list of serial hardware offers, with the demo port at its end.
#[must_use]
pub fn with_demo(mut ports: Vec<String>) -> Vec<String> {
    if !ports.iter().any(|p| is_demo(p)) {
        ports.push(DEMO_PORT.to_string());
    }
    ports
}

/// Host name the simulated board answers to.
const HOST: &str = "devserial-demo";

/// Gap between two lines of the boot log.
const BOOT_LINE: Duration = Duration::from_millis(120);

/// How long the shell stays quiet before the board logs something on its own.
const BACKGROUND_EVERY: Duration = Duration::from_secs(25);

const RESET: &str = "\x1b[0m";
const GREEN: &str = "\x1b[32m";
const BOLD_GREEN: &str = "\x1b[1;32m";
const BOLD_BLUE: &str = "\x1b[1;34m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";

/// Run the simulated board on its own task.
///
/// `to_host` carries what the board sends, `from_host` what is typed to it.
/// The task ends when either side is closed, which is when the port is.
pub fn spawn<W, R>(to_host: W, from_host: R)
where
    W: AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut board = Board::new(to_host, from_host);
        if let Err(e) = board.run().await {
            tracing::debug!(error = %e, "the demo board stopped");
        }
    });
}

/// What the board is waiting for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    User,
    Password,
    Shell,
}

/// What a finished input line asks of the board.
enum After {
    /// The board has already answered.
    Nothing,
    Prompt,
    Login,
    Reboot,
}

struct Board<W, R> {
    out: W,
    input: R,
    started: Instant,
    line: String,
    stage: Stage,
    last_cr: bool,
    background: usize,
}

impl<W, R> Board<W, R>
where
    W: AsyncWrite + Unpin + Send,
    R: AsyncRead + Unpin + Send,
{
    fn new(out: W, input: R) -> Self {
        Self {
            out,
            input,
            started: Instant::now(),
            line: String::new(),
            stage: Stage::User,
            last_cr: false,
            background: 0,
        }
    }

    async fn run(&mut self) -> std::io::Result<()> {
        loop {
            self.boot().await?;
            if !self.session().await? {
                return Ok(());
            }
        }
    }

    async fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.out.write_all(text.as_bytes()).await?;
        self.out.flush().await
    }

    async fn send_line(&mut self, text: &str) -> std::io::Result<()> {
        self.send(&format!("{text}\r\n")).await
    }

    /// A kernel message with the time since the board started.
    fn kernel(&self, text: &str) -> String {
        let elapsed = self.started.elapsed();
        format!(
            "[{:5}.{:06}] {text}",
            elapsed.as_secs(),
            elapsed.subsec_micros()
        )
    }

    async fn boot(&mut self) -> std::io::Result<()> {
        self.started = Instant::now();
        self.stage = Stage::User;
        self.line.clear();
        let kernel = [
            "Booting Linux on physical CPU 0x0000000000 [0x410fd083]",
            "Linux version 6.12.40-demo (builder@devserial) #1 SMP PREEMPT",
            "Machine model: devserial demo board",
            "Memory: 1984M/2048M available",
            "smp: Brought up 1 node, 4 CPUs",
            "clocksource: arch_sys_counter: mask: 0xffffffffffffff",
            "serial0: ttyAMA0 at MMIO 0xfe201000 (irq = 36) is a PL011 rev2",
            "printk: console [ttyAMA0] enabled",
            "mmc0: new ultra high speed SDR104 SDXC card at address 59b4",
            "EXT4-fs (mmcblk0p2): mounted filesystem with ordered data mode",
            "systemd[1]: systemd 257 running in system mode",
            "systemd[1]: Hostname set to <devserial-demo>.",
        ];
        for text in kernel {
            let line = self.kernel(text);
            self.send_line(&line).await?;
            tokio::time::sleep(BOOT_LINE).await;
        }
        let units = [
            "Started Journal Service.",
            "Mounted /boot/firmware.",
            "Started Network Configuration.",
            "Reached target Network.",
            "Started OpenSSH server daemon.",
            "Started Sensor Logger.",
        ];
        for unit in units {
            self.send_line(&format!("[{GREEN}  OK  {RESET}] {unit}"))
                .await?;
            tokio::time::sleep(BOOT_LINE).await;
        }
        let warning = self.kernel(&format!(
            "{YELLOW}bme280 1-0076: humidity reading out of range, retrying{RESET}"
        ));
        self.send_line(&warning).await?;
        self.send_line("").await?;
        self.send_line("Demo Linux 1.0 devserial-demo ttyAMA0")
            .await?;
        self.send_line("").await?;
        // A real board prints /etc/issue here. This one says what nobody
        // could guess: there is no account to know.
        self.send_line(LOGIN_HINT).await?;
        self.send_line("").await?;
        self.send("devserial-demo login: ").await
    }

    /// Answer input until the board reboots (`true`) or the port goes away
    /// (`false`).
    async fn session(&mut self) -> std::io::Result<bool> {
        let mut buffer = [0u8; 256];
        let mut quiet_since = Instant::now();
        loop {
            let wake = quiet_since + BACKGROUND_EVERY;
            tokio::select! {
                read = self.input.read(&mut buffer) => {
                    let count = read?;
                    if count == 0 {
                        return Ok(false);
                    }
                    quiet_since = Instant::now();
                    for &byte in &buffer[..count] {
                        if matches!(self.key(byte).await?, Some(After::Reboot)) {
                            return Ok(true);
                        }
                    }
                }
                () = tokio::time::sleep_until(wake), if self.stage == Stage::Shell => {
                    quiet_since = Instant::now();
                    self.background_message().await?;
                }
            }
        }
    }

    /// A message the board logs on its own, printed above the prompt the way
    /// a console shows kernel messages between commands.
    async fn background_message(&mut self) -> std::io::Result<()> {
        let messages = [
            "wlan0: link becomes ready".to_string(),
            format!(
                "{YELLOW}thermal thermal_zone0: temperature 71 C above passive trip point{RESET}"
            ),
            "usb 1-1.3: new full-speed USB device number 4 using xhci_hcd".to_string(),
            format!("{RED}mmc0: error -110 whilst initialising SD card, retrying{RESET}"),
            "sensord: T=21.6 C RH=45.9 % p=1013.2 hPa".to_string(),
        ];
        let text = messages[self.background % messages.len()].clone();
        self.background += 1;
        let line = self.kernel(&text);
        let typed = self.line.clone();
        self.send(&format!("\r\n{line}\r\n")).await?;
        self.prompt().await?;
        self.send(&typed).await
    }

    async fn prompt(&mut self) -> std::io::Result<()> {
        self.send(&format!(
            "{BOLD_GREEN}demo@{HOST}{RESET}:{BOLD_BLUE}~{RESET}$ "
        ))
        .await
    }

    /// Take one typed byte; a finished line returns what follows it.
    async fn key(&mut self, byte: u8) -> std::io::Result<Option<After>> {
        let was_cr = std::mem::replace(&mut self.last_cr, byte == b'\r');
        match byte {
            b'\n' if was_cr => Ok(None),
            b'\r' | b'\n' => {
                self.send("\r\n").await?;
                let line = std::mem::take(&mut self.line);
                let after = self.finish(line.trim()).await?;
                match after {
                    After::Prompt => self.prompt().await?,
                    After::Login => {
                        self.stage = Stage::User;
                        self.send_line("").await?;
                        self.send("devserial-demo login: ").await?;
                    }
                    After::Nothing | After::Reboot => {}
                }
                Ok(Some(after))
            }
            0x03 => {
                self.line.clear();
                self.send("^C\r\n").await?;
                if self.stage == Stage::Shell {
                    self.prompt().await?;
                } else {
                    self.stage = Stage::User;
                    self.send("devserial-demo login: ").await?;
                }
                Ok(None)
            }
            0x08 | 0x7f => {
                if self.line.pop().is_some() && self.stage != Stage::Password {
                    self.send("\x08 \x08").await?;
                }
                Ok(None)
            }
            byte if byte.is_ascii_graphic() || byte == b' ' => {
                self.line.push(char::from(byte));
                if self.stage != Stage::Password {
                    self.send(&char::from(byte).to_string()).await?;
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn finish(&mut self, line: &str) -> std::io::Result<After> {
        match self.stage {
            Stage::User if line.is_empty() => {
                self.send("devserial-demo login: ").await?;
                Ok(After::Nothing)
            }
            Stage::User => {
                self.stage = Stage::Password;
                self.send("Password: ").await?;
                Ok(After::Nothing)
            }
            Stage::Password => {
                self.stage = Stage::Shell;
                for text in [
                    "",
                    "Welcome to Demo Linux 1.0. This board is simulated by devserial.",
                    "Type help for the commands it knows.",
                    "",
                ] {
                    self.send_line(text).await?;
                }
                Ok(After::Prompt)
            }
            Stage::Shell => self.command(line).await,
        }
    }

    async fn command(&mut self, line: &str) -> std::io::Result<After> {
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else {
            return Ok(After::Prompt);
        };
        let args: Vec<&str> = words.collect();
        if let Some(lines) = canned(name) {
            for line in lines {
                self.send_line(&line).await?;
            }
            return Ok(After::Prompt);
        }
        match name {
            "uname" => {
                let text = if args.contains(&"-a") {
                    "Linux devserial-demo 6.12.40-demo #1 SMP PREEMPT aarch64 GNU/Linux"
                } else {
                    "Linux"
                };
                self.send_line(text).await?;
            }
            "uptime" => {
                let minutes = self.started.elapsed().as_secs() / 60;
                self.send_line(&format!(
                    " up {minutes} min,  1 user,  load average: 0.08, 0.05, 0.01"
                ))
                .await?;
            }
            "date" => {
                let now = chrono::Utc::now().format("%a %b %e %H:%M:%S UTC %Y");
                self.send_line(&now.to_string()).await?;
            }
            "cat" => self.cat(args.first().copied()).await?,
            "dmesg" => {
                for text in [
                    "printk: console [ttyAMA0] enabled".to_string(),
                    "EXT4-fs (mmcblk0p2): mounted filesystem with ordered data mode".to_string(),
                    format!(
                        "{YELLOW}bme280 1-0076: humidity reading out of range, retrying{RESET}"
                    ),
                    "wlan0: link becomes ready".to_string(),
                ] {
                    let line = self.kernel(&text);
                    self.send_line(&line).await?;
                }
            }
            "ping" => {
                self.ping(args.first().copied().unwrap_or("192.0.2.1"))
                    .await?;
            }
            "clear" => self.send("\x1b[2J\x1b[H").await?,
            "reboot" => {
                for unit in [
                    "Stopped Sensor Logger.",
                    "Stopped OpenSSH server daemon.",
                    "Unmounted /boot/firmware.",
                ] {
                    self.send_line(&format!("[{GREEN}  OK  {RESET}] {unit}"))
                        .await?;
                    tokio::time::sleep(BOOT_LINE).await;
                }
                let line = self.kernel("reboot: Restarting system");
                self.send_line(&line).await?;
                tokio::time::sleep(Duration::from_secs(1)).await;
                return Ok(After::Reboot);
            }
            "exit" | "logout" => return Ok(After::Login),
            other => {
                self.send_line(&format!("-bash: {other}: command not found"))
                    .await?;
            }
        }
        Ok(After::Prompt)
    }

    async fn cat(&mut self, file: Option<&str>) -> std::io::Result<()> {
        match file {
            Some("/etc/os-release") => {
                for text in [
                    "PRETTY_NAME=\"Demo Linux 1.0\"",
                    "NAME=\"Demo Linux\"",
                    "VERSION_ID=\"1.0\"",
                    "ID=demo",
                ] {
                    self.send_line(text).await?;
                }
            }
            Some("notes.txt") => {
                self.send_line(
                    "This board is simulated by devserial. Nothing here is real hardware.",
                )
                .await?;
            }
            Some("/proc/cpuinfo") => {
                for core in 0..4 {
                    self.send_line(&format!("processor\t: {core}")).await?;
                    self.send_line("model name\t: ARMv8 Processor rev 3 (v8l)")
                        .await?;
                }
            }
            Some(other) => {
                self.send_line(&format!("cat: {other}: No such file or directory"))
                    .await?;
            }
            None => {}
        }
        Ok(())
    }

    async fn ping(&mut self, host: &str) -> std::io::Result<()> {
        self.send_line(&format!("PING {host} 56(84) bytes of data."))
            .await?;
        for seq in 1..=4 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let tenths = 31 + seq * 4;
            self.send_line(&format!(
                "64 bytes from {host}: icmp_seq={seq} ttl=64 time={CYAN}{}.{}{RESET} ms",
                tenths / 10,
                tenths % 10
            ))
            .await?;
        }
        self.send_line("").await?;
        self.send_line(&format!("--- {host} ping statistics ---"))
            .await?;
        self.send_line("4 packets transmitted, 4 received, 0% packet loss")
            .await
    }
}

/// The answer of a command that always prints the same, if `name` is one.
fn canned(name: &str) -> Option<Vec<String>> {
    let lines: &[&str] = match name {
        "help" => &[
            "This is a simulated board. Try these commands:",
            "  uname -a   uptime   date   whoami   hostname",
            "  ls         cat /etc/os-release   free -h   df -h",
            "  ip addr    sensors  dmesg    ps     ping HOST",
            "  clear      reboot   exit",
        ],
        "free" => &[
            "               total        used        free      shared  buff/cache   available",
            "Mem:           1.9Gi       212Mi       1.4Gi       2.1Mi       318Mi       1.7Gi",
            "Swap:          511Mi          0B       511Mi",
        ],
        "df" => &[
            "Filesystem      Size  Used Avail Use% Mounted on",
            "/dev/mmcblk0p2   29G  3.1G   25G  12% /",
            "/dev/mmcblk0p1  510M   64M  447M  13% /boot/firmware",
        ],
        "ip" | "ifconfig" => &[
            "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 state UNKNOWN",
            "    inet 127.0.0.1/8 scope host lo",
            "2: wlan0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 state UP",
            "    inet 192.0.2.42/24 brd 192.0.2.255 scope global wlan0",
        ],
        "ps" => &[
            "  PID TTY          TIME CMD",
            "    1 ?        00:00:01 systemd",
            "  211 ?        00:00:00 sensord",
            "  402 ttyAMA0  00:00:00 bash",
            "  417 ttyAMA0  00:00:00 ps",
        ],
        "whoami" => &["demo"],
        "hostname" => &[HOST],
        "ls" => {
            return Some(vec![format!(
                "{BOLD_BLUE}firmware{RESET}  {BOLD_BLUE}logs{RESET}  notes.txt  \
                 {BOLD_GREEN}read-sensor.sh{RESET}"
            )]);
        }
        "sensors" => {
            return Some(vec![
                "cpu_thermal-virtual-0".to_string(),
                format!("temp1:        {YELLOW}+58.4 C{RESET}"),
                String::new(),
                "bme280-i2c-1-76".to_string(),
                "temp1:        +21.6 C".to_string(),
                "humidity1:    45.9 %RH".to_string(),
                "pressure1:    1013.2 hPa".to_string(),
            ]);
        }
        _ => return None,
    };
    Some(lines.iter().map(|l| (*l).to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// Read what the board sends until `needle` appears, and return it all.
    async fn until(out: &mut DuplexStream, needle: &str) -> String {
        let mut seen = String::new();
        let mut buffer = [0u8; 1024];
        while !seen.contains(needle) {
            let count = out.read(&mut buffer).await.unwrap();
            assert!(
                count > 0,
                "the board closed before {needle:?}; it sent {seen:?}"
            );
            seen.push_str(&String::from_utf8_lossy(&buffer[..count]));
        }
        seen
    }

    async fn logged_in() -> (DuplexStream, DuplexStream) {
        let (board_out, mut out) = tokio::io::duplex(64 * 1024);
        let (mut input, board_in) = tokio::io::duplex(1024);
        spawn(board_out, board_in);
        let boot = until(&mut out, "login: ").await;
        assert!(
            boot.contains(LOGIN_HINT),
            "the boot does not say how to log in: {boot:?}"
        );
        input.write_all(b"demo\r").await.unwrap();
        until(&mut out, "Password: ").await;
        input.write_all(b"secret\r").await.unwrap();
        let shown = until(&mut out, "$ ").await;
        assert!(
            !shown.contains("secret"),
            "the password was echoed: {shown:?}"
        );
        (out, input)
    }

    #[tokio::test(start_paused = true)]
    async fn the_board_boots_logs_in_and_answers_a_command() {
        let (mut out, mut input) = logged_in().await;
        input.write_all(b"uname -a\r").await.unwrap();
        let answer = until(&mut out, "$ ").await;
        assert!(answer.contains("uname -a\r\n"), "{answer:?}");
        assert!(answer.contains("Linux devserial-demo"), "{answer:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_command_is_refused_like_a_shell_does() {
        let (mut out, mut input) = logged_in().await;
        input.write_all(b"frobnicate\r\n").await.unwrap();
        let answer = until(&mut out, "$ ").await;
        assert!(
            answer.contains("frobnicate: command not found"),
            "{answer:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_board_logs_on_its_own_and_restores_the_typed_line() {
        let (mut out, mut input) = logged_in().await;
        input.write_all(b"upt").await.unwrap();
        until(&mut out, "upt").await;
        let message = until(&mut out, "$ upt").await;
        assert!(message.contains("wlan0: link becomes ready"), "{message:?}");
    }

    #[test]
    fn the_demo_is_offered_once_after_the_hardware() {
        let ports = with_demo(vec!["/dev/cu.usbserial-1".to_string()]);
        assert_eq!(ports, ["/dev/cu.usbserial-1", DEMO_PORT]);
        assert_eq!(with_demo(ports.clone()), ports);
    }
}
