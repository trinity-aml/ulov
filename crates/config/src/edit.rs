//! Точечная правка `init.yaml`: адрес трекера, который нашёл сам Ulov.
//!
//! [`crate::marshal_yaml`] переписывает файл целиком, без комментариев
//! пользователя; здесь меняется одна строка.

use std::io::Write;
use std::path::Path;

use crate::UnixMode;
use crate::parse::{go_quote, split_kv, strip_inline_comment};

/// Текст с новым `host` в секции трекера. Секции или строки `host` нет —
/// добавляются. `None` — неизвестный трекер, или разбор нового текста отличается
/// от прежнего чем-то ещё, кроме `host`.
pub fn with_tracker_host(text: &str, tracker: &str, host: &str) -> Option<String> {
    let mut want = crate::parse(text).0;
    let section = want.trackers.get(tracker)? as *const _;
    let same = |name: &str| {
        want.trackers
            .get(name)
            .is_some_and(|t| std::ptr::eq(t, section))
    };

    let new_host = format!("host: {}", go_quote(host));
    let mut out = String::new();
    let mut inside = false;
    let mut header_end = None;
    let mut replaced = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent == 0
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some(name) = strip_inline_comment(trimmed).strip_suffix(':')
        {
            inside = same(name);
            out.push_str(line);
            if inside {
                header_end = Some(out.len());
            }
            continue;
        }
        if inside && indent == 2 && split_kv(trimmed).0 == "host" {
            // Комментарий после значения остаётся.
            let raw = trimmed.split_once(':').map_or("", |(_, v)| v.trim_start());
            let comment = &raw[strip_inline_comment(raw).len()..];
            let end = &line[line.trim_end_matches(['\r', '\n']).len()..];
            out.push_str(&format!("  {new_host}{comment}{end}"));
            replaced = true;
            continue;
        }
        out.push_str(line);
    }
    if !replaced {
        match header_end {
            Some(at) => {
                let gap = if out[..at].ends_with('\n') { "" } else { "\n" };
                out.insert_str(at, &format!("{gap}  {new_host}\n"));
            }
            None => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&format!("{tracker}:\n  {new_host}\n"));
            }
        }
    }

    want.trackers.get_mut(tracker)?.host = host.to_string();
    (crate::parse(&out).0 == want).then_some(out)
}

/// Записывает новый `host` трекера в `init.yaml`: временный файл рядом с теми же
/// правами и `rename`. По ссылке меняется сам файл, а не ссылка.
pub fn save_tracker_host(path: &Path, tracker: &str, host: &str) -> Result<(), String> {
    let shown = path.display();
    let real = path.canonicalize().map_err(|e| format!("{shown}: {e}"))?;
    let text = std::fs::read_to_string(&real).map_err(|e| format!("{shown}: {e}"))?;
    let new = with_tracker_host(&text, tracker, host)
        .ok_or_else(|| format!("{shown}: no safe place for the host of {tracker}"))?;
    let permissions = std::fs::metadata(&real)
        .map_err(|e| format!("{shown}: {e}"))?
        .permissions();
    let tmp = real.with_file_name(format!("init.yaml.tmp-host-{}", std::process::id()));
    // Остаток прошлой неудачи.
    let _ = std::fs::remove_file(&tmp);
    let write = || {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .unix_mode(0o600)
            .open(&tmp)?;
        f.write_all(new.as_bytes())?;
        f.set_permissions(permissions)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &real)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{shown}: {e}")
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const NEW: &str = "https://ru2.rudub.work";

    fn edit(text: &str) -> String {
        with_tracker_host(text, "Rudub", NEW).unwrap()
    }

    #[test]
    fn only_the_host_line_changes() {
        let text = "# мой конфиг\nlistenport: 9118\n\nRutor:\n  host: \"https://rutor.is\"\n\nRudub: # озвучка\n  # host: \"https://old\"\n  host: \"https://rudub.world\"   # главный адрес\n  parseDelay: 5000\n  login:\n    u: \"a#b\"\n    p: \"c\"\n\nToloka:\n  host: \"https://toloka.to\"\n";
        assert_eq!(
            edit(text),
            text.replace(
                "host: \"https://rudub.world\"   #",
                "host: \"https://ru2.rudub.work\"   #"
            )
        );
    }

    /// Строка глубже — не адрес трекера, а `host` бывает и после `login:`.
    #[test]
    fn the_host_after_a_nested_block() {
        let text = "Rudub:\n  login:\n    host: x\n    u: a\n  host: b\n";
        assert_eq!(
            edit(text),
            text.replace("host: b", &format!("host: \"{NEW}\""))
        );
    }

    #[test]
    fn a_missing_host_or_section_is_added() {
        assert_eq!(
            edit("Rudub:\n  log: true\nRutor:\n  log: true\n"),
            format!("Rudub:\n  host: \"{NEW}\"\n  log: true\nRutor:\n  log: true\n")
        );
        assert_eq!(edit("Rudub:"), format!("Rudub:\n  host: \"{NEW}\"\n"));
        assert_eq!(
            edit("listenport: 1"),
            format!("listenport: 1\nRudub:\n  host: \"{NEW}\"\n")
        );
        assert_eq!(edit("listenport: 1\n"), edit("listenport: 1"));
        assert_eq!(edit(""), format!("Rudub:\n  host: \"{NEW}\"\n"));
    }

    #[test]
    fn crlf_unquoted_and_repeated_hosts() {
        assert_eq!(
            edit("Rudub:\r\n  host: https://a # x\r\n  log: true\r\n"),
            format!("Rudub:\r\n  host: \"{NEW}\" # x\r\n  log: true\r\n")
        );
        // Действует последняя строка, поэтому меняются все.
        assert_eq!(
            edit("Rudub:\n  host: a\n  host: b\n"),
            format!("Rudub:\n  host: \"{NEW}\"\n  host: \"{NEW}\"\n")
        );
    }

    #[test]
    fn the_old_section_name_and_unknown_trackers() {
        assert_eq!(
            with_tracker_host("Anilibria:\n  host: x\n", "Aniliberty", NEW).unwrap(),
            format!("Anilibria:\n  host: \"{NEW}\"\n")
        );
        assert_eq!(with_tracker_host("", "Nope", NEW), None);
    }

    /// Адрес, который разбор прочёл бы иначе, не пишется.
    #[test]
    fn a_host_that_does_not_survive_the_round_trip_is_refused() {
        assert_eq!(with_tracker_host("", "Rudub", "a\nlistenport: 1"), None);
    }

    #[test]
    fn the_file_keeps_its_mode_and_a_link_stays_a_link() {
        let dir = std::env::temp_dir().join(format!("ulov-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.yaml");
        let link = dir.join("init.yaml");
        std::fs::write(&real, "Rudub:\n  host: a\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();

        save_tracker_host(&link, "Rudub", NEW).unwrap();
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            format!("Rudub:\n  host: \"{NEW}\"\n")
        );
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);

        assert!(save_tracker_host(&dir.join("no.yaml"), "Rudub", NEW).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
