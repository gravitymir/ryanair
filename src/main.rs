//! Слежение за ценами Ryanair (только для себя) с веб-страницей управления.
//!
//!   ryanair-watch.exe          -> страница http://localhost:7610/ + проверки по расписанию
//!   ryanair-watch.exe --once   -> одна проверка сейчас и выход
//!
//! Рядом с exe:
//!   config.json - направления, часы проверок, валюта, порог; создаётся сам, правится
//!                 со страницы (порт - только в файле, после перезапуска);
//!   data/       - state.json, history.jsonl, last_report.txt, cache/ (аэропорты, маршруты).
//!
//! Один запрос на направление (farfnd/v4/oneWayFares): страна или аэропорт -> страна
//! или аэропорт, самая дешёвая цена по каждой паре аэропортов на days_ahead дней вперёд.
//! Не больше 2 проверок в день всего - по расписанию и кнопкой вместе.
//! Отдельно раз в неделю - расписание всех рейсов по дням (timetable.rs, ~запрос на
//! пару аэропортов и месяц, с паузами), чтобы на странице были все рейсы, а не только
//! самые дешёвые.
//! Если ПК был выключен в час проверки, она выполнится сразу после запуска.

mod api;
mod check;
mod config;
mod timetable;
mod web;

use chrono::Local;
use config::{Config, MAX_CHECKS_PER_DAY};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use web::App;

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Раз в минуту: пора по расписанию, ещё не проверяли и лимит не исчерпан -> проверка.
/// Ошибка сети -> следующая попытка не раньше чем через час.
fn scheduler(app: Arc<App>) {
    let mut retry_after = None;
    loop {
        let now = Local::now();
        let cfg = app.config();
        let state = check::load_state(&app.data);
        let due = check::last_check(&state).map_or(true, |t| t < web::last_slot(&cfg, now));
        let allowed = check::checks_today(&state) < MAX_CHECKS_PER_DAY;
        if due && allowed && retry_after.map_or(true, |r| now >= r) {
            match app.run_check() {
                Ok(report) => {
                    print!("{report}");
                    retry_after = None;
                }
                Err(e) => {
                    eprintln!("{} ошибка: {e}; повтор через час", now.format("%H:%M"));
                    retry_after = Some(now + chrono::Duration::hours(1));
                }
            }
        }
        start_timetable(&app);
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// Догрузка расписания в отдельном потоке (может идти несколько минут), если не идёт уже
/// и не ждём повтора после ошибки. Ничего не устарело - выходит сразу, без запросов.
fn start_timetable(app: &Arc<App>) {
    use std::sync::atomic::Ordering;
    let st = &app.tt;
    if st.retry_after.lock().unwrap().map_or(false, |r| Local::now() < r) {
        return;
    }
    if st.running.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let st = &app.tt;
        match timetable::refresh(&app.config(), &app.data, st) {
            Ok(_) => *st.error.lock().unwrap() = None,
            Err(e) => {
                eprintln!("{} {e}; повтор через час", Local::now().format("%H:%M"));
                *st.error.lock().unwrap() = Some(e);
                *st.retry_after.lock().unwrap() = Some(Local::now() + chrono::Duration::hours(1));
            }
        }
        st.running.store(false, Ordering::SeqCst);
    });
}

fn main() {
    let dir = exe_dir();
    let cfg_path = dir.join("config.json");
    let cfg = match Config::load_or_create(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let data = dir.join("data");
    let _ = std::fs::create_dir_all(&data);
    let port = cfg.port;
    let app = Arc::new(App {
        cfg: Mutex::new(cfg),
        cfg_path,
        data,
        check_lock: Mutex::new(()),
        tt: timetable::Status::default(),
    });

    if std::env::args().any(|a| a == "--once") {
        match app.run_check() {
            Ok(report) => print!("{report}"),
            Err(e) => {
                eprintln!("ошибка: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let times: Vec<String> =
        app.config().check_at.iter().map(|t| t.format("%H:%M").to_string()).collect();
    println!("ryanair-watch: проверки в {}; Ctrl+C - выход", times.join(", "));
    {
        let app = app.clone();
        std::thread::spawn(move || scheduler(app));
    }
    if let Err(e) = web::serve(app, port) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
