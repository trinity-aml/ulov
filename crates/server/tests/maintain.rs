//! Сверка `ulov maintain` с jacred-go: `tests/golden/maintain.json` построен
//! `tools/server-golden` (`maintaingen`) настоящим бинарником на копии сида
//! `/dev/*`. Шаги идут по порядку в тех же каталогах; у каждого сверяются код
//! выхода, stdout, stderr и файлы `fdb/` и `backup/`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Step {
    name: String,
    dir: String,
    args: Vec<String>,
    #[serde(default)]
    init: String,
    code: i32,
    stdout: String,
    stderr: String,
    files: BTreeMap<String, String>,
}

fn date(n: i64) -> String {
    let today = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date();
    let d = today.checked_sub(jiff::Span::new().days(n)).unwrap();
    format!("{:02}-{:02}-{:04}", d.day(), d.month(), d.year())
}

fn tokens(s: &str) -> String {
    (0..=9).fold(s.into(), |s: String, n| {
        s.replace(&format!("DAY{n}"), &date(n))
    })
}

fn untokens(s: &str) -> String {
    (0..=9).fold(s.into(), |s: String, n| {
        s.replace(&date(n), &format!("DAY{n}"))
    })
}

fn copy_seed(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(tokens(e.file_name().to_str().unwrap()));
        if e.file_type().unwrap().is_dir() {
            copy_seed(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), to).unwrap();
        }
    }
}

/// Файлы под `dir` (путь от `root`, даты — метки) и начало их SHA-256.
fn files(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries {
        let p = e.unwrap().path();
        if p.is_dir() {
            files(root, &p, out);
        } else {
            let sum = Sha256::digest(std::fs::read(&p).unwrap());
            let sum = sum[..8].iter().map(|b| format!("{b:02x}")).collect();
            let name = p.strip_prefix(root).unwrap().to_str().unwrap();
            out.insert(untokens(name), sum);
        }
    }
}

#[test]
fn maintains_like_go() {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let steps: Vec<Step> =
        serde_json::from_slice(&std::fs::read(golden.join("maintain.json")).unwrap()).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    for dir in ["nodata", "nofdb/Data", "clean/Data/fdb", "flat/Data/fdb"] {
        std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
    }
    let keys: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(golden.join("dev/keys.json")).unwrap()).unwrap();
    for dir in ["seed", "one", "good"] {
        let data = tmp.path().join(dir).join("Data");
        copy_seed(&golden.join("dev/seed"), &data);
        // Бакет, на месте которого каталог: пустых каталогов git не хранит.
        let db = ulov_filedb::Db::new(Default::default(), data);
        std::fs::create_dir_all(db.path_db(&keys["dir"])).unwrap();
    }
    // Каталоги `one` и `good` — сид без части файлов: список — из эталона.
    for dir in ["one", "good"] {
        let step = steps.iter().find(|s| s.dir == dir).unwrap();
        let root = tmp.path().join(dir);
        let mut have = BTreeMap::new();
        files(&root, &root.join("Data/fdb"), &mut have);
        files(&root, &root.join("Data/backup"), &mut have);
        for name in have.keys().filter(|n| !step.files.contains_key(*n)) {
            std::fs::remove_file(root.join(tokens(name))).unwrap();
        }
        // День снимков без файлов — тоже испорченная копия.
        for day in std::fs::read_dir(root.join("Data/backup")).unwrap() {
            let (day, mut left) = (day.unwrap().path(), BTreeMap::new());
            files(&root, &day, &mut left);
            if left.is_empty() {
                std::fs::remove_dir_all(day).unwrap();
            }
        }
        let db = ulov_filedb::Db::new(Default::default(), root.join("Data"));
        std::fs::remove_dir(db.path_db(&keys["dir"])).unwrap();
    }

    for s in &steps {
        let dir = tmp.path().join(&s.dir);
        let init = dir.join("init.yaml");
        let _ = std::fs::remove_file(&init).or_else(|_| std::fs::remove_dir(&init));
        match s.init.as_str() {
            "" => {}
            "DIR" => std::fs::create_dir(&init).unwrap(),
            text => std::fs::write(&init, text).unwrap(),
        }
        let mut before = BTreeMap::new();
        files(&dir, &dir, &mut before);
        let args: Vec<String> = s.args.iter().map(|a| tokens(a)).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = ulov_server::maintain::run(&args, &dir, &mut out, &mut err).unwrap();
        let text = |b: Vec<u8>| {
            let s = untokens(&String::from_utf8(b).unwrap());
            s.replace(&format!("{}/", dir.display()), "")
        };
        let named = |go: &str| go.replace("jacred maintain", "ulov maintain");
        assert_eq!(text(out), named(&s.stdout), "{}", s.name);
        // Go называет операцию: «read init.yaml: is a directory».
        let want = named(&s.stderr).replace("(read init.yaml: ", "(");
        assert_eq!(text(err), want, "{}", s.name);
        assert_eq!(code, s.code, "{}", s.name);
        let (mut got, mut after) = (BTreeMap::new(), BTreeMap::new());
        files(&dir, &dir.join("Data/fdb"), &mut got);
        files(&dir, &dir.join("Data/backup"), &mut got);
        assert_eq!(got, s.files, "{}", s.name);
        files(&dir, &dir, &mut after);
        if !s.stdout.contains("restored ") {
            assert_eq!(after, before, "{}: отчёт ничего не меняет", s.name);
        }
    }
}
