//! `ulov maintain` — проверка базы и восстановление бакетов без сервера
//! (`cmd/maintain.go` в jacred-go). То же делают `/dev/findcorrupt` и
//! `/dev/restorebucket`; команда нужна, когда сервер не поднимается или занят.
//! Тексты — как у Go: их сверяет `tests/maintain.rs`.

use std::io::Write;
use std::path::Path;

use ulov_filedb::{Db, go_errno_text};

const USAGE: &str = "ulov maintain — offline FileDB integrity check and restore

  ulov maintain [--mode=report|restore] [--date=DD-MM-YYYY] [--key=<fdbKey>]

  --mode=report    scan for unreadable buckets and print what could restore
                   them. Changes nothing. The default.
  --mode=restore   restore every unreadable bucket from a snapshot, or just
                   --key if given.
  --date           restore from a chosen snapshot day instead of the newest.
  --key            act on one bucket key (as report prints it).

Run it from the directory that holds init.yaml and Data/, the same place the
server runs from. The server does not have to be stopped for --mode=report.
For --mode=restore, stop it: a bucket with unflushed changes is refused anyway,
but a running parser can write the file again underneath you.
";

struct Flags {
    mode: String,
    date: String,
    key: String,
}

/// `flag.FlagSet.Parse` для трёх строковых флагов: `-x`, `--x`, `x=значение` или
/// значение следующим словом; первое слово не флаг и `--` кончают разбор.
/// Ошибка — строка для stderr, у справки она пустая.
fn parse_flags(args: &[String]) -> Result<Flags, String> {
    let mut f = Flags {
        mode: "report".into(),
        date: String::new(),
        key: String::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(body) = arg.strip_prefix('-') else {
            break;
        };
        let body = body.strip_prefix('-').unwrap_or(body);
        if body.is_empty() {
            break;
        }
        if body.starts_with(['-', '=']) {
            return Err(format!("bad flag syntax: {arg}\n"));
        }
        let (name, value) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };
        let slot = match name {
            "mode" => &mut f.mode,
            "date" => &mut f.date,
            "key" => &mut f.key,
            "h" | "help" => return Err(String::new()),
            _ => return Err(format!("flag provided but not defined: -{name}\n")),
        };
        *slot = match value.or_else(|| args.next().cloned()) {
            Some(value) => value,
            None => return Err(format!("flag needs an argument: -{name}\n")),
        };
    }
    Ok(f)
}

/// Выполняет команду в каталоге `dir` (там `init.yaml` и `Data/`) и возвращает
/// код выхода: 0 — всё читается (у отчёта — или есть годные снимки), 1 — что-то
/// осталось испорченным, 2 — неверный вызов.
pub fn run(
    args: &[String],
    dir: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<i32> {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(e) => {
            write!(err, "{e}{USAGE}")?;
            return Ok(2);
        }
    };
    let restore = match flags.mode.to_lowercase().as_str() {
        "report" => false,
        "restore" => true,
        _ => {
            write!(err, "maintain: unknown mode {:?}\n\n{USAGE}", flags.mode)?;
            return Ok(2);
        }
    };

    // Из настроек нужна только раскладка файлов (`fdbPathLevels`). Без init.yaml
    // `load_config` записал бы файл по умолчанию, а отчёт ничего не меняет.
    let config = dir.join("init.yaml");
    let cfg = if config.exists() {
        match ulov_config::load_config(&config) {
            Ok(loaded) => loaded.config,
            Err(e) => {
                let e = go_errno_text(&e);
                writeln!(
                    err,
                    "maintain: could not read init.yaml ({e}) — using defaults"
                )?;
                ulov_config::Config::defaults()
            }
        }
    } else {
        writeln!(
            err,
            "maintain: no init.yaml here — using default path layout"
        )?;
        ulov_config::Config::defaults()
    };
    if let Err(e) = std::fs::metadata(dir.join("Data/fdb")) {
        let e = go_errno_text(&e);
        writeln!(err, "maintain: no Data/fdb here (stat Data/fdb: {e})")?;
        writeln!(
            err,
            "Run this from the directory that holds init.yaml and Data/."
        )?;
        return Ok(2);
    }

    let db = Db::new(cfg, dir.join("Data"));
    if let Err(e) = db.rebuild_indexes() {
        writeln!(err, "maintain: could not load the index: {e}")?;
        return Ok(1);
    }
    let one = flags.key.trim();
    let keys = if one.is_empty() {
        writeln!(out, "scanning buckets…")?;
        db.unreadable_keys()
    } else {
        vec![one.into()]
    };
    if keys.is_empty() {
        writeln!(out, "clean: no unreadable buckets")?;
        return Ok(0);
    }

    writeln!(out, "{} unreadable bucket(s):", keys.len())?;
    let mut restorable = 0;
    for key in &keys {
        // Есть снимок и снимок читается — разное: живой файл и снимок бывают
        // одним inode, и запись поверх портит оба.
        let (good, bad): (Vec<_>, Vec<_>) = db
            .snapshots_for_key(key)
            .into_iter()
            .partition(|c| c.readable);
        let good: Vec<String> = good
            .iter()
            .map(|c| format!("{} ({} records)", c.date, c.records))
            .collect();
        let bad: Vec<String> = bad.into_iter().map(|c| c.date).collect();
        writeln!(out, "  {key}")?;
        if !good.is_empty() {
            restorable += 1;
            writeln!(out, "      restorable from: {}", good.join(", "))?;
            if !bad.is_empty() {
                writeln!(out, "      also damaged in: {}", bad.join(", "))?;
            }
        } else if !bad.is_empty() {
            writeln!(
                out,
                "      NO READABLE SNAPSHOT; present but damaged in: {}",
                bad.join(", ")
            )?;
        } else {
            writeln!(
                out,
                "      NO SNAPSHOT at all; the next save of this key rewrites it, and\n      \
                 its records come back on the next sweep"
            )?;
        }
    }

    if !restore {
        writeln!(
            out,
            "\n{restorable} of {} have a readable snapshot. Re-run with --mode=restore to use it.",
            keys.len()
        )?;
        return Ok(i32::from(restorable < keys.len()));
    }

    writeln!(out)?;
    let results: Vec<_> = if one.is_empty() {
        db.restore_all_unreadable(&flags.date)
            .into_iter()
            .map(|r| {
                let done = r.restored.then_some((r.restored_from, r.records));
                (r.key, done.ok_or(r.error))
            })
            .collect()
    } else {
        let r = db.restore_bucket_from_snapshot(one, &flags.date);
        vec![(one.to_string(), r.map(|c| (c.date, c.records)))]
    };
    let mut done = 0;
    for (key, result) in &results {
        match result {
            Ok((date, records)) => {
                done += 1;
                writeln!(out, "  restored {key} from {date} ({records} records)")?;
            }
            Err(e) => writeln!(out, "  FAILED {key}: {e}")?,
        }
    }
    let failed = results.len() - done;
    let left = db.unreadable_keys().len();
    writeln!(
        out,
        "\n{done} restored, {failed} failed, {left} unreadable bucket(s) left"
    )?;
    Ok(i32::from(failed > 0 || left > 0))
}
