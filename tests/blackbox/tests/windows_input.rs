//! Black-Box Tests: real Windows input through `deskdive mcp`. A small window logs what it
//! receives, so these tests check delivered keys and text instead of DeskDive's own report.
//!
//! Zero internal `deskdive-*` crate imports are permitted here.
#![cfg(windows)]

#[allow(dead_code)]
mod common;

use common::{JsonVal, McpClient, TempSandbox, mcp_result_json};
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// `$env:DD_NO_PASTE`: ignore Ctrl+V, as terminals and locked-down fields do.
/// `$env:DD_TAKEOVER_AT`: press F13 as another program once the box holds this many characters.
const RECEIVER: &str = r#"
Add-Type -ReferencedAssemblies System.Windows.Forms,System.Drawing -TypeDefinition @'
using System; using System.IO; using System.Runtime.InteropServices; using System.Windows.Forms;
public class Box : TextBox {
  [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  public string Dir; public int TakeoverAt;
  void Log(string line) { File.AppendAllText(Path.Combine(Dir, "events.txt"), line + "\n"); }
  protected override void WndProc(ref Message m) {
    long l = m.LParam.ToInt64();
    if (m.Msg == 0x100 || m.Msg == 0x104)
      Log("key vk=" + (m.WParam.ToInt64() & 0xFF) + " scan=" + ((l >> 16) & 0xFF) + " ext=" + ((l >> 24) & 1));
    if (m.Msg == 0x201) Log("click");
    if (m.Msg == 0x203) Log("doubleclick");
    base.WndProc(ref m);
  }
  protected override void OnTextChanged(EventArgs e) {
    base.OnTextChanged(e);
    // An emoji arrives in two halves; the default encoding throws on the first one.
    File.WriteAllText(Path.Combine(Dir, "text.txt"), Text, new System.Text.UTF8Encoding(false, false));
    if (TakeoverAt > 0 && Text.Length >= TakeoverAt) {
      TakeoverAt = 0; keybd_event(0x7C, 0, 0, UIntPtr.Zero); keybd_event(0x7C, 0, 2, UIntPtr.Zero);
    }
  }
}
'@
$form = New-Object Windows.Forms.Form
$form.TopMost = $true; $form.FormBorderStyle = 'None'; $form.WindowState = 'Maximized'
$box = New-Object Box
$box.Dir = $env:DD_DIR; $box.TakeoverAt = [int]$env:DD_TAKEOVER_AT
$box.ShortcutsEnabled = -not $env:DD_NO_PASTE
$box.MaxLength = 0; $box.Multiline = $true; $box.Dock = 'Fill'
$form.Controls.Add($box)
$form.Add_Shown({ $form.Activate(); $box.Focus(); [IO.File]::WriteAllText("$env:DD_DIR\ready.txt", 'ready') })
[Windows.Forms.Application]::Run($form)
"#;

/// Both tests own the whole desktop, so they must not run at the same time.
static DESKTOP: Mutex<()> = Mutex::new(());

struct Receiver {
    _desktop: MutexGuard<'static, ()>,
    child: Child,
    dir: PathBuf,
}

impl Receiver {
    fn start(sb: &TempSandbox, takeover_at: usize, no_paste: bool) -> Self {
        let desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
        let script = sb.write("receiver.ps1", RECEIVER);
        let dir = script.parent().expect("sandbox dir").to_path_buf();
        let child = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .env("DD_DIR", &dir)
            .env("DD_TAKEOVER_AT", takeover_at.to_string())
            .env("DD_NO_PASTE", if no_paste { "1" } else { "" })
            .stdin(Stdio::null())
            .spawn()
            .expect("start receiver window");
        let rx = Self {
            _desktop: desktop,
            child,
            dir,
        };
        rx.wait("receiver window", 60, |r| r.read("ready.txt") == "ready");
        rx
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn wait(&self, what: &str, secs: u64, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; text={:?} events={:?}",
                self.read("text.txt"),
                self.read("events.txt")
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_mcp(sb: &TempSandbox) -> McpClient {
    let mut cmd = sb.command();
    cmd.arg("mcp");
    let mut mcp = McpClient::spawn(cmd);
    mcp.initialize();
    mcp
}

fn act(mcp: &mut McpClient, action: &str) -> JsonVal {
    let seen = mcp_result_json(&mcp.call_tool("desktop_observe", r#"{"include_image":false}"#));
    let done = mcp_result_json(&mcp.call_tool("desktop_act", &format!(r#"{{"action":{action}}}"#)));
    println!("{action} -> {done:?} (observed {seen:?})");
    done
}

fn status(result: &JsonVal) -> Option<&str> {
    result.get("status").and_then(JsonVal::as_str)
}

const CENTER: &str = r#"{"point":{"x":0.5,"y":0.5}}"#;

#[test]
fn windows_receives_exact_text_keys_and_double_clicks() {
    let sb = TempSandbox::new("windows_input");
    let rx = Receiver::start(&sb, 0, false);
    let mut mcp = start_mcp(&sb);
    let click = act(
        &mut mcp,
        &format!(r#"{{"click":{{"target":{CENTER},"count":2}}}}"#),
    );
    assert_eq!(status(&click), Some("executed"));
    rx.wait("double-click", 10, |r| {
        r.read("events.txt").contains("doubleclick")
    });

    // Short text is typed. Every character arrives, including a surrogate pair, and the string is not sent in a burst.
    let text = "Zażółć a=1&b 🙂.";
    let started = Instant::now();
    let typed = act(&mut mcp, &format!(r#"{{"text":"{text}"}}"#));
    let elapsed = started.elapsed();
    assert_eq!(status(&typed), Some("executed"));
    rx.wait("complete text", 10, |r| r.read("text.txt") == text);
    let least = Duration::from_millis(15) * (text.chars().count() as u32 - 1);
    assert!(elapsed >= least, "typed in {elapsed:?}, expected {least:?}");

    // (chord, virtual key, scan code, extended): arrows must not look like the numeric keypad.
    for (chord, vk, scan, ext) in [
        (r#"["Down"]"#, 40, 80, 1),
        (r#"["ArrowLeft"]"#, 37, 75, 1),
        (r#"["Home"]"#, 36, 71, 1),
        (r#"["F5"]"#, 116, 63, 0),
        (r#"["Ctrl",","]"#, 188, 51, 0),
    ] {
        let pressed = act(&mut mcp, &format!(r#"{{"key":{{"chord":{chord}}}}}"#));
        assert_eq!(status(&pressed), Some("executed"), "{chord}");
        let want = format!("key vk={vk} scan={scan} ext={ext}");
        rx.wait(&want, 10, |r| r.read("events.txt").contains(&want));
    }
}

#[test]
fn windows_typing_stops_on_takeover_and_reports_partial_text() {
    let sb = TempSandbox::new("windows_takeover");
    let rx = Receiver::start(&sb, 5, false);
    let mut mcp = start_mcp(&sb);
    act(&mut mcp, &format!(r#"{{"click":{{"target":{CENTER}}}}}"#));

    let text = "abcdefghijklmnop";
    let typed = act(&mut mcp, &format!(r#"{{"text":"{text}"}}"#));
    assert_eq!(status(&typed), Some("applied_unverified"));
    let reason = typed.get("reason").and_then(JsonVal::as_str).unwrap_or("");
    assert!(
        reason.starts_with("partial(") && reason.contains("/16)"),
        "{reason}"
    );
    thread::sleep(Duration::from_millis(500));
    let got = rx.read("text.txt");
    assert!(
        text.starts_with(&got) && got.len() >= 5 && got.len() < text.len(),
        "{got:?}"
    );
}

fn powershell(script: &str) -> String {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .expect("run powershell");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn windows_long_text_is_pasted_fast_and_the_clipboard_is_restored() {
    let sb = TempSandbox::new("windows_paste");
    let rx = Receiver::start(&sb, 0, false);
    powershell("Set-Clipboard -Value 'keep me'");
    let mut mcp = start_mcp(&sb);
    act(&mut mcp, &format!(r#"{{"click":{{"target":{CENTER}}}}}"#));

    let text = "https://example.com/?a=1 Zażółć 🙂 ".repeat(120);
    let started = Instant::now();
    let pasted = act(&mut mcp, &format!(r#"{{"text":"{text}"}}"#));
    let elapsed = started.elapsed();
    assert_eq!(status(&pasted), Some("executed"));
    rx.wait("pasted text", 10, |r| r.read("text.txt") == text);
    println!("{} characters in {elapsed:?}", text.chars().count());
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    assert_eq!(powershell("Get-Clipboard -Raw"), "keep me");
}

#[test]
fn windows_long_text_is_typed_when_the_window_refuses_paste() {
    let sb = TempSandbox::new("windows_no_paste");
    let rx = Receiver::start(&sb, 0, true);
    let mut mcp = start_mcp(&sb);
    act(&mut mcp, &format!(r#"{{"click":{{"target":{CENTER}}}}}"#));

    let text = "typed because paste is off here";
    let typed = act(&mut mcp, &format!(r#"{{"text":"{text}"}}"#));
    assert_eq!(status(&typed), Some("executed"));
    rx.wait("typed text", 10, |r| r.read("text.txt") == text);
}
