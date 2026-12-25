use crate::{product_cli::desktop_executable_path, AUTOSTART_ARG};
use auto_launch::{AutoLaunch, AutoLaunchBuilder, MacOSLaunchMode};
use std::io;

/// 与桌面插件使用相同的名称、程序路径及启动参数。
pub(crate) fn registration() -> io::Result<AutoLaunch> {
    AutoLaunchBuilder::new()
        .set_app_name("PrintBridge")
        .set_app_path(&desktop_executable_path()?.to_string_lossy())
        .set_args(&[AUTOSTART_ARG])
        .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
        .build()
        .map_err(io::Error::other)
}

/// 只升级仍由系统启用的旧注册项。
pub(crate) fn migrate() -> io::Result<()> {
    let launch = registration()?;
    if launch.is_enabled().map_err(io::Error::other)? {
        return upgrade(&launch);
    }
    #[cfg(target_os = "macos")]
    migrate_login_item(&launch)?;
    Ok(())
}

/// 匹配旧版无参数的命令，保留用户自定义参数及其他程序的注册项。
#[cfg(any(windows, target_os = "linux", test))]
fn legacy_command(command: &str, executable: &str) -> bool {
    let command = command.trim();
    command == executable || command == format!("\"{executable}\"")
}

/// 只修改 Run 下的命令，不覆盖任务管理器的启用状态。
#[cfg(windows)]
fn upgrade(launch: &AutoLaunch) -> io::Result<()> {
    use winreg::{
        enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
        RegKey,
    };
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
        KEY_READ | KEY_SET_VALUE,
    )?;
    let command: String = key.get_value(launch.get_app_name())?;
    if legacy_command(&command, launch.get_app_path()) {
        key.set_value(
            launch.get_app_name(),
            &format!("\"{}\" {AUTOSTART_ARG}", launch.get_app_path()),
        )?;
    }
    Ok(())
}

/// 只替换旧版生成的启动命令，保留桌面环境添加的禁用标记等设置。
#[cfg(any(target_os = "linux", test))]
fn desktop_entry(entry: &str, executable: &str) -> Option<String> {
    let line = entry.lines().find(|line| line.starts_with("Exec="))?;
    if !legacy_command(&line[5..], executable) {
        return None;
    }
    Some(entry.replacen(line, &format!("{} {AUTOSTART_ARG}", line.trim_end()), 1))
}

/// 定位 auto-launch 创建的用户注册文件。
#[cfg(unix)]
fn upgrade(launch: &AutoLaunch) -> io::Result<()> {
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("missing home directory"))?;
    #[cfg(target_os = "linux")]
    let path = home.join(".config/autostart/PrintBridge.desktop");
    #[cfg(target_os = "macos")]
    let path = home.join("Library/LaunchAgents/PrintBridge.plist");
    upgrade_file(&path, launch.get_app_path())
}

/// 只原子替换普通文件，保留原权限和用户自行管理的符号链接。
#[cfg(unix)]
fn upgrade_file(path: &std::path::Path, executable: &str) -> io::Result<()> {
    use std::{fs, io::Write};
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Ok(());
    }
    let entry = fs::read_to_string(path)?;
    #[cfg(target_os = "linux")]
    let updated = desktop_entry(&entry, executable);
    #[cfg(target_os = "macos")]
    let updated = launch_agent(&entry, executable);
    if let Some(updated) = updated {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(updated.as_bytes())?;
        file.as_file().set_permissions(metadata.permissions())?;
        file.persist(path)?;
    }
    Ok(())
}

/// 仅匹配 auto-launch 旧版写出的单参数 ProgramArguments 数组。
#[cfg(any(target_os = "macos", test))]
fn launch_agent(entry: &str, executable: &str) -> Option<String> {
    let old = format!("<array><string>{executable}</string></array>");
    let new =
        format!("<array><string>{executable}</string><string>{AUTOSTART_ARG}</string></array>");
    entry.contains(&old).then(|| entry.replacen(&old, &new, 1))
}

/// 旧版 macOS CLI 注册的是 .app 登录项。新注册失败时保留旧项。
#[cfg(target_os = "macos")]
fn migrate_login_item(launch: &AutoLaunch) -> io::Result<()> {
    let Some((bundle, _)) = launch.get_app_path().split_once(".app/") else {
        return Ok(());
    };
    let legacy = AutoLaunch::new(
        launch.get_app_name(),
        &format!("{bundle}.app"),
        MacOSLaunchMode::AppleScript,
        &[] as &[&str],
        &[] as &[&str],
        "",
    );
    // auto-launch 的登录项查询只比对名称，避免误删其他目录下的同名应用。
    let result = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            r#"on run argv
            set itemName to item 1 of argv
            tell application "System Events"
                if exists login item itemName then return path of login item itemName
            end tell
        end run"#,
            legacy.get_app_name(),
        ])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ));
    }
    if String::from_utf8_lossy(&result.stdout).trim_end() == legacy.get_app_path() {
        launch.enable().map_err(io::Error::other)?;
        if let Err(error) = legacy.disable() {
            launch.disable().map_err(io::Error::other)?;
            return Err(io::Error::other(error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn upgrades_only_owned_entry_once_and_preserves_permissions() {
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup");
        #[cfg(target_os = "macos")]
        let old = "<key>ProgramArguments</key>\n  <array><string>/app</string></array>";
        #[cfg(target_os = "linux")]
        let old = "[Desktop Entry]\nExec=/app \nHidden=true\n";
        fs::write(&path, old).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        upgrade_file(&link, "/app").unwrap();
        upgrade_file(&path, "/other").unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&path).unwrap(), old);
        upgrade_file(&path, "/app").unwrap();
        upgrade_file(&path, "/app").unwrap();
        assert_eq!(
            fs::read_to_string(&path)
                .unwrap()
                .matches(AUTOSTART_ARG)
                .count(),
            1
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
    }

    #[test]
    fn upgrades_only_old_startup_commands() {
        let exe = r"C:\Program Files\PrintBridge.exe";
        assert!(legacy_command(&format!("{exe} "), exe));
        assert!(legacy_command(&format!("\"{exe}\""), exe));
        assert!(!legacy_command(&format!("{exe} --autostart"), exe));
        assert!(!legacy_command("other.exe", exe));
        let desktop = "Exec=/bin/print-bridge \nHidden=true";
        let updated = desktop_entry(desktop, "/bin/print-bridge").unwrap();
        assert_eq!(updated, "Exec=/bin/print-bridge --autostart\nHidden=true");
        assert!(desktop_entry(&updated, "/bin/print-bridge").is_none());
        let plist = "<array><string>/app</string></array>";
        let updated = launch_agent(plist, "/app").unwrap();
        assert!(updated.contains("<string>--autostart</string>"));
        assert!(launch_agent(&updated, "/app").is_none());
        assert!(launch_agent(plist, "/other").is_none());
    }
}
