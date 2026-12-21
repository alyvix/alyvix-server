// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! XDG autostart entry in the home of each Alyvix user.
//!
//! A user owns their home and can put a link under any name in it, while this service is root.
//! So no name of a home is trusted twice: every folder is opened by one name, below a folder
//! that is already open, and never through a link. An entry is written with the file system
//! identity of its user: the kernel gives the new folders and the file to the user, and it
//! refuses what the user could not do alone.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, renameat};
use nix::sys::stat::{Mode, SFlag, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, User, setfsgid, setfsuid, unlinkat};

use super::{Account, ClientLaunch};

/// The folders of the entry, from the home down.
const FOLDERS: [&str; 2] = [".config", "autostart"];
const ENTRY_FILE: &str = "alyvix_client.desktop";
const TEMP_FILE: &str = "alyvix_client.desktop.tmp";
/// Marks the entries written by this service.
const MARKER: &str = "X-Alyvix-Client=true";
/// Far more than an entry of this service takes: a larger file is read only up to here.
const MAX_ENTRY_BYTES: u64 = 64 * 1024;

fn entry_path(home: &Path) -> PathBuf {
    FOLDERS.iter().fold(home.to_path_buf(), |path, folder| path.join(folder)).join(ENTRY_FILE)
}

/// Open a folder without following a link. `parent` is the open folder that holds `name`;
/// without it `name` is a whole path.
fn open_folder(parent: Option<&OwnedFd>, name: &Path) -> nix::Result<OwnedFd> {
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    match parent {
        Some(parent) => openat(parent, name, flags, Mode::empty()),
        None => open(name, flags, Mode::empty()),
    }
}

/// The autostart folder of a home; `create` makes the folders that are missing.
fn autostart_folder(home: &Path, create: bool) -> Result<OwnedFd> {
    let mut folder = open_folder(None, home).context("open the home")?;
    for name in FOLDERS {
        if create {
            match mkdirat(&folder, name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(err) => return Err(err).with_context(|| format!("create the folder {name}")),
            }
        }
        folder = match open_folder(Some(&folder), Path::new(name)) {
            Ok(next) => next,
            Err(Errno::ELOOP | Errno::ENOTDIR) => bail!("{name} in the home is a link or a file: it has to be a plain folder"),
            Err(err) => return Err(err).with_context(|| format!("open the folder {name}")),
        };
    }
    Ok(folder)
}

/// While this value lives, the files of this thread are opened and created with the identity
/// of a user and not as root.
struct ActingAs {
    uid: Uid,
    gid: Gid,
}

impl ActingAs {
    fn new(user: &User) -> Result<Self> {
        let acting = Self { gid: setfsgid(user.gid), uid: setfsuid(user.uid) };
        // Both calls answer the identity that was there before, also when they change nothing:
        // only a second call tells whether the first one took effect.
        if setfsuid(user.uid) != user.uid || setfsgid(user.gid) != user.gid {
            bail!("this service cannot take the identity of the user: it has to run as root");
        }
        Ok(acting)
    }
}

impl Drop for ActingAs {
    fn drop(&mut self) {
        setfsuid(self.uid);
        setfsgid(self.gid);
    }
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
        if remove_stale_entry(&home) {
            removed.push(Account { domain: String::new(), username });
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
    // An agent runs the test cases of a tenant: never as root.
    anyhow::ensure!(!user.uid.is_root(), "an agent cannot run as root");
    write_entry(&user, entry, update_existing).with_context(|| format!("cannot write {}", entry_path(&user.dir).display()))
}

/// Delete the entry of a home when this service wrote it; says whether it did. This runs as
/// root, so the entry is read only when it is a plain file: a link, a pipe or a device under
/// its name is left alone, and so is a file that does not carry the marker.
fn remove_stale_entry(home: &Path) -> bool {
    let Ok(autostart) = autostart_folder(home, false) else {
        return false;
    };
    // Without O_NONBLOCK the opening of a pipe would wait for a writer.
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let Ok(entry) = openat(&autostart, ENTRY_FILE, flags, Mode::empty()) else {
        return false;
    };
    let plain = fstat(&entry).is_ok_and(|stat| (SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT) == SFlag::S_IFREG);
    let mut text = String::new();
    let ours = plain
        && std::fs::File::from(entry).take(MAX_ENTRY_BYTES).read_to_string(&mut text).is_ok()
        && text.contains(MARKER);
    if !ours {
        return false;
    }
    match unlinkat(&autostart, ENTRY_FILE, UnlinkatFlags::NoRemoveDir) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!("Unable to delete {}: {err}", entry_path(home).display());
            false
        }
    }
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

/// Write the entry of a user atomically (temporary file, then rename), as that user. An entry
/// that is already there is written again only with `replace`.
fn write_entry(user: &User, contents: &str, replace: bool) -> Result<()> {
    let _acting = ActingAs::new(user)?;
    let autostart = autostart_folder(&user.dir, true)?;
    if !replace && fstatat(&autostart, ENTRY_FILE, AtFlags::AT_SYMLINK_NOFOLLOW).is_ok() {
        return Ok(());
    }
    // What a write that was cut short left behind; most times there is nothing.
    match unlinkat(&autostart, TEMP_FILE, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(err) => return Err(err).context("remove the old temporary file"),
    }
    // O_EXCL: the file is a new one, never something that was put under the name meanwhile.
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let temp = openat(&autostart, TEMP_FILE, flags, Mode::S_IRUSR | Mode::S_IWUSR).context("create the temporary file")?;
    let mut file = std::fs::File::from(temp);
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    renameat(&autostart, TEMP_FILE, &autostart, ENTRY_FILE).context("put the entry in its place")?;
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

    fn scratch_home() -> (PathBuf, User) {
        let home = std::env::temp_dir().join(format!("alyvix-autostart-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).unwrap();
        let mut user = User::from_uid(nix::unistd::getuid()).unwrap().unwrap();
        user.dir.clone_from(&home);
        (home, user)
    }

    #[test]
    fn the_entry_is_written_in_new_folders_and_replaced_only_on_request() {
        let (home, user) = scratch_home();
        let (first, second) = (format!("first\n{MARKER}\n"), format!("second\n{MARKER}\n"));

        write_entry(&user, &first, false).unwrap();
        write_entry(&user, &second, false).unwrap();
        assert_eq!(std::fs::read_to_string(entry_path(&home)).unwrap(), first);
        write_entry(&user, &second, true).unwrap();
        assert_eq!(std::fs::read_to_string(entry_path(&home)).unwrap(), second);
        assert!(!entry_path(&home).with_file_name(TEMP_FILE).exists());

        assert!(remove_stale_entry(&home));
        assert!(!entry_path(&home).exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_link_in_the_place_of_a_folder_is_not_followed() {
        let (home, user) = scratch_home();
        let (elsewhere, _) = scratch_home();
        std::os::unix::fs::symlink(&elsewhere, home.join(".config")).unwrap();

        let refused = write_entry(&user, MARKER, true).unwrap_err();
        assert!(format!("{refused:#}").contains("has to be a plain folder"), "{refused:#}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(!remove_stale_entry(&home));
        for folder in [home, elsewhere] {
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn only_a_plain_file_with_the_marker_is_deleted() {
        let (home, _) = scratch_home();
        let autostart = entry_path(&home).parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&autostart).unwrap();
        let target = home.join("target");
        std::fs::write(&target, MARKER).unwrap();

        std::os::unix::fs::symlink(&target, entry_path(&home)).unwrap();
        assert!(!remove_stale_entry(&home));
        std::fs::remove_file(entry_path(&home)).unwrap();

        nix::unistd::mkfifo(&entry_path(&home), Mode::S_IRWXU).unwrap();
        assert!(!remove_stale_entry(&home));
        std::fs::remove_file(entry_path(&home)).unwrap();

        std::fs::write(entry_path(&home), "[Desktop Entry]\n").unwrap();
        assert!(!remove_stale_entry(&home));
        assert!(target.exists() && entry_path(&home).exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn exec_argument_escapes_metacharacters() {
        assert_eq!(quote_exec_argument("100% \"done\""), "\"100%% \\\"done\\\"\"");
    }
}
