//! Пишет для init.yaml те же файлы, что `tools/config-golden` для Go:
//! `<префикс>.out.yaml`, `<префикс>.json`, `<префикс>.warnings`.
//! Нужен, чтобы сверить разбор Rust и Go на файле, который нельзя класть в репозиторий.
//!
//! `cargo run -p ulov-config --example dump -- <init.yaml> <префикс вывода>`

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, prefix] = args.as_slice() else {
        eprintln!("использование: dump <init.yaml> <префикс вывода>");
        return ExitCode::from(2);
    };
    let loaded = match ulov_config::load_config(input) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let json = serde_json::to_string_pretty(&loaded.config).expect("сериализация конфига");
    let warnings: String = loaded.warnings.iter().map(|w| format!("{w}\n")).collect();
    let writes = [
        (
            format!("{prefix}.out.yaml"),
            ulov_config::marshal_yaml(&loaded.config),
        ),
        (format!("{prefix}.json"), json + "\n"),
        (format!("{prefix}.warnings"), warnings),
    ];
    for (path, text) in writes {
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("{path}: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
