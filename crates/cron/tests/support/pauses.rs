//! Журнал пауз (`ulov_cron::PauseLog`) у сайтов, где между страницами
//! списка идут запросы раздач.

/// Паузы и страницы списка (`is_page`) по порядку, без запросов раздач.
/// Запрос сразу после паузы остаётся всегда: пауза не на своём месте — перед
/// раздачей, а не перед страницей, — тоже должна быть видна.
pub fn pages_and_pauses(lines: Vec<String>, is_page: impl Fn(&str) -> bool) -> Vec<String> {
    let paused = |l: &str| l.starts_with("pause ");
    lines
        .iter()
        .enumerate()
        .filter(|(i, l)| paused(l) || is_page(l) || (*i > 0 && paused(&lines[i - 1])))
        .map(|(_, l)| l.clone())
        .collect()
}
