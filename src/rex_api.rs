use crate::fs_util::find_bin_in_path;
use std::path::PathBuf;
use std::process::Command;

pub(crate) fn find_rex_binary() -> Option<PathBuf> {
    std::env::var_os("REXIPE_REX_BIN")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| std::path::absolute(find_bin_in_path("rex")?).ok())
}

/// Parse `api: revision <N>` from `rex version` output.
pub fn parse_rex_api_revision(version_output: &str) -> Option<u32> {
    for line in version_output.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("api:") else {
            continue;
        };
        let rest = rest.trim();
        let Some(after_rev) = rest.strip_prefix("revision") else {
            continue;
        };
        let num_str = after_rev
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("");
        if !num_str.is_empty() {
            if let Ok(rev) = num_str.parse::<u32>() {
                return Some(rev);
            }
        }
    }
    None
}

pub fn detect_rex_api_revision() -> Option<u32> {
    let output = Command::new(find_rex_binary()?)
        .arg("version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_rex_api_revision(&stdout)
}

/// Evaluate a comma-separated integer revision constraint (e.g. `>=24`, `>=24, <60`, `=41`, `41`).
pub fn check_rex_api_constraint(constraint: &str, rev: u32) -> Result<bool, String> {
    let trimmed = constraint.trim();
    if trimmed.is_empty() {
        return Err("rex_api constraint cannot be empty".to_string());
    }

    for raw_clause in trimmed.split(',') {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            return Err(format!(
                "invalid empty clause in rex_api constraint '{constraint}'"
            ));
        }

        let (op, num_str) = if let Some(n) = clause.strip_prefix(">=") {
            (">=", n.trim())
        } else if let Some(n) = clause.strip_prefix("<=") {
            ("<=", n.trim())
        } else if let Some(n) = clause.strip_prefix("==") {
            ("==", n.trim())
        } else if let Some(n) = clause.strip_prefix('>') {
            (">", n.trim())
        } else if let Some(n) = clause.strip_prefix('<') {
            ("<", n.trim())
        } else if let Some(n) = clause.strip_prefix('=') {
            ("=", n.trim())
        } else {
            ("=", clause)
        };

        let target: u32 = num_str.parse().map_err(|_| {
            format!("invalid rex_api constraint clause '{clause}' in '{constraint}'")
        })?;

        let matched = match op {
            ">=" => rev >= target,
            "<=" => rev <= target,
            ">" => rev > target,
            "<" => rev < target,
            "==" | "=" => rev == target,
            _ => unreachable!(),
        };
        if !matched {
            return Ok(false);
        }
    }

    Ok(true)
}
