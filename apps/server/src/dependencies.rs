use std::env;

/// 验证 headless 打印所需的 CUPS 命令，系统 Office 转换器按任务探测。
pub fn preflight() -> Result<(), String> {
    let path = env::var_os("PATH").unwrap_or_default();
    for program in ["lp", "lpstat", "lpoptions"] {
        if !env::split_paths(&path).any(|dir| dir.join(program).is_file()) {
            return Err(format!("missing {program}; install cups-client"));
        }
    }
    Ok(())
}
