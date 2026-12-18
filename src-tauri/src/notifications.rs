//! Desktop notifications for blocked events and log gaps.
//!
//! macOS uses the built-in Notification Center through `osascript`, so no
//! extra plugin or entitlement is required. Other platforms keep the in-app
//! toast and report that system notifications are not wired yet.

pub fn send(title: &str, body: &str) -> Result<(), String> {
    if title.trim().is_empty() || body.trim().is_empty() {
        return Err("通知标题和内容不能为空".into());
    }
    #[cfg(target_os = "macos")]
    {
        let title = escape(title);
        let body = escape(body);
        let script = format!("display notification \"{body}\" with title \"{title}\"");
        let status = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .status()
            .map_err(|error| format!("无法发送系统通知：{error}"))?;
        if !status.success() {
            return Err("系统通知发送失败".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, body);
        Err("系统通知当前仅支持 macOS；应用内提醒仍然可用".into())
    }
}

#[cfg(target_os = "macos")]
fn escape(value: &str) -> String {
    // Backslashes first: escaping quotes afterwards would otherwise double the
    // backslashes this step introduces. Newlines become spaces because
    // AppleScript string literals cannot span lines.
    let escaped_backslashes = value.replace('\\', "\\\\");
    escaped_backslashes
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn notification_text_is_escaped_for_applescript() {
        assert_eq!(super::escape("a\"b\\c\nd"), "a\\\"b\\\\c d");
    }

    #[test]
    fn empty_text_is_rejected() {
        assert!(super::send("", "body").is_err());
    }
}
