// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! XDG autostart entry in the home of each Alyvix user.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::unistd::{User, chown};

use super::{Account, ClientLaunch};

const ENTRY_FILE: &str = "alyvix_client.desktop";
/// Marks the entries written by this service.
const MARKER: &str = "X-Alyvix-Client=true";

fn entry_path(home: &Path) -> PathBuf {
    home.join(".config").join("autostart").join(ENTRY_FILE)
}

/// Keep the autostart entry of every account; delete the entries of the other local users.
/// Returns the accounts whose entry was deleted. `update_existing` rewrites the entries.
pub fn sync(accounts: &[Account], launch: &ClientLaunch, update_existing: bool) -> Result<Vec<Account>> {
    let wanted: Vec<&str> = accounts.iter().map(|a| a.username.as_str()).collect();
    let mut removed = Vec::new();
    for (username, home) in local_users() {
        if wanted.iter().any(|name| name.eq_ignore_ascii_case(&username)) {
            continue;
        }
        let path = entry_path(&home);
        let ours = std::fs::read_to_string(&path).is_ok_and(|text| text.contains(MARKER));
        if ours {
            match std::fs::remove_file(&path) {
                Ok(()) => removed.push(Account { domain: String::new(), username }),
                Err(err) => tracing::error!("Unable to delete {}: {err}", path.display()),
            }
        }
    }

    let entry = render_entry(launch);
    for account in accounts {
        // One account that cannot be written (unknown user, ...) must not block the others.
        if let Err(err) = ensure_entry(account, &entry, update_existing) {
            tracing::error!(class_name = "LogonTask", "Unable to write the autostart entry of {account}: {err:#}");
        }
    }
    Ok(removed)
}

fn ensure_entry(account: &Account, entry: &str, update_existing: bool) -> Result<()> {
    let user = User::from_name(&account.username)
        .context("cannot look up the user")?
        .context("the user does not exist")?;
    let path = entry_path(&user.dir);
    if update_existing || !path.exists() {
        write_entry(&user, &path, entry).with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

/// `(name, home)` of the accounts in `/etc/passwd`.
// shortcut: only local accounts are scanned for stale entries; use NSS enumeration if directory
// (LDAP/SSSD) users must be cleaned up too.
fn local_users() -> Vec<(String, PathBuf)> {
    let Ok(passwd) = std::fs::read_to_string("/etc/passwd") else {
        return Vec::new();
    };
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            Some((fields.first()?.to_string(), PathBuf::from(fields.get(5)?)))
        })
        .collect()
}

fn python(launch: &ClientLaunch) -> String {
    if launch.python_home.is_empty() {
        "/usr/bin/python3".to_owned()
    } else {
        format!("{}/python3", launch.python_home.trim_end_matches('/'))
    }
}

fn render_entry(launch: &ClientLaunch) -> String {
    let python = python(launch);
    let script = launch.script.display().to_string();
    let workdir = launch.script.parent().map(|dir| dir.display().to_string()).unwrap_or_default();
    let mut exec: Vec<String> = vec![quote_exec_argument(&python), quote_exec_argument(&script)];
    exec.extend(launch.arguments().iter().map(|argument| quote_exec_argument(argument)));
    format!(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName=Alyvix Client\n\
         Comment=Starts the Alyvix client in the graphical session.\n\
         Exec={}\nTryExec={python}\nPath={workdir}\nTerminal=false\nStartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n{MARKER}\n",
        exec.join(" "),
    )
}

/// Quoting of the `Exec` key of the desktop entry specification.
fn quote_exec_argument(argument: &str) -> String {
    let mut quoted = String::from("\"");
    for character in argument.chars() {
        match character {
            '\\' | '"' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Write atomically (temporary file, then rename) and give the files to the user.
fn write_entry(user: &User, path: &Path, contents: &str) -> Result<()> {
    let autostart = path.parent().context("entry path has no folder")?;
    for dir in [autostart.parent(), Some(autostart)].into_iter().flatten() {
        if !dir.exists() {
            std::fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))?;
            chown(dir, Some(user.uid), Some(user.gid)).with_context(|| format!("chown {}", dir.display()))?;
        }
    }
    let temp = path.with_extension("desktop.tmp");
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }
    chown(&temp, Some(user.uid), Some(user.gid))?;
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_starts_the_script_with_the_chosen_python() {
        let launch = ClientLaunch {
            python_home: "/opt/venv/bin/".to_owned(),
            script: PathBuf::from("/usr/lib/alyvix/alyvix_client/alyvix_client.py"),
            orchestrator_port: 7443,
            ca_certificate: PathBuf::from("/var/lib/alyvix/certs/internal/ca.crt"),
            log_level: "error".to_owned(),
        };
        let entry = render_entry(&launch);
        assert!(entry.contains(
            "Exec=\"/opt/venv/bin/python3\" \"/usr/lib/alyvix/alyvix_client/alyvix_client.py\" \"--orchestrator-port\" \
             \"7443\" \"--ca-cert\" \"/var/lib/alyvix/certs/internal/ca.crt\" \"--log-level\" \"error\"\n"
        ));
        assert!(entry.contains("Path=/usr/lib/alyvix/alyvix_client\n"));
        assert!(entry.contains(MARKER));
    }

    #[test]
    fn exec_argument_escapes_metacharacters() {
        assert_eq!(quote_exec_argument("100% \"done\""), "\"100%% \\\"done\\\"\"");
    }
}
