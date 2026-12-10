//! Веб-страница и JSON для неё. Простой HTTP на std, поток на соединение.
//!   GET  /                     - страница (page.html вшита в exe)
//!   GET  /api/state            - настройки, цены последней проверки, минимумы, счётчик
//!   GET  /api/flights          - все рейсы окна по дням (расписание + цены, где известны)
//!   GET  /api/airports         - аэропорты Ryanair (кеш 7 дней)
//!   GET  /api/routes?from=DUB  - куда летают из аэропорта (кеш 7 дней)
//!   GET  /api/history?from=DUB&to=KRK - история цен маршрута
//!   POST /api/config           - сохранить настройки (JSON как config.json)
//!   POST /api/check            - проверить сейчас (в пределах дневного лимита)
//!   POST /api/load             - догрузить расписание и цены по дням сейчас

use crate::api;
use crate::check;
use crate::config::{Config, MAX_CHECKS_PER_DAY};
use crate::dayprices;
use crate::timetable;
use chrono::{DateTime, Duration, Local, TimeZone};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const PAGE: &str = include_str!("page.html");
const ICON: &[u8] = include_bytes!("../assets/icon.ico");
const MAX_BODY: usize = 64 * 1024;

pub struct App {
    pub cfg: Mutex<Config>,
    pub cfg_path: PathBuf,
    pub data: PathBuf,
    /// Одна проверка за раз (расписание и кнопка).
    pub check_lock: Mutex<()>,
    /// Догрузка расписания рейсов (timetable.rs).
    pub tt: timetable::Status,
}

impl App {
    pub fn config(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    /// Проверка с защитой от одновременного запуска.
    pub fn run_check(&self) -> Result<String, String> {
        let _guard = self.check_lock.try_lock().map_err(|_| "проверка уже идёт".to_string())?;
        check::run(&self.config(), &self.data)
    }
}

/// Догрузка расписания, затем цен по дням в отдельном потоке (минуты). Ничего не устарело -
/// выходит сразу, без запросов. По расписанию (user = false): не во время уже идущей и не
/// раньше часа после ошибки. По действию человека (настройки, «Загрузить сейчас»): без
/// ожидания после ошибки, а идущая догрузка начинается заново с нынешними настройками.
pub fn start_load(app: &Arc<App>, user: bool) {
    let st = &app.tt;
    if user {
        *st.retry_after.lock().unwrap() = None;
    } else if st.retry_after.lock().unwrap().map_or(false, |r| Local::now() < r) {
        return;
    }
    if st.running.swap(true, Ordering::SeqCst) {
        if user {
            st.restart.store(true, Ordering::SeqCst);
        }
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let st = &app.tt;
        let result = loop {
            st.restart.store(false, Ordering::SeqCst);
            let cfg = app.config();
            let r = timetable::refresh(&cfg, &app.data, st).and_then(|_| {
                if st.interrupted() {
                    Ok(0)
                } else {
                    dayprices::refresh(&cfg, &app.data, st)
                }
            });
            if !st.interrupted() {
                break r;
            }
            println!("настройки поменялись - догрузка заново");
        };
        match result {
            Ok(_) => *st.error.lock().unwrap() = None,
            Err(e) => {
                eprintln!("{} {e}; повтор через час", Local::now().format("%H:%M"));
                *st.error.lock().unwrap() = Some(e);
                *st.retry_after.lock().unwrap() = Some(Local::now() + Duration::hours(1));
            }
        }
        st.running.store(false, Ordering::SeqCst);
    });
}

/// Последняя проверка по расписанию, не позже `now`.
pub fn last_slot(cfg: &Config, now: DateTime<Local>) -> DateTime<Local> {
    let today = now.date_naive();
    for day in [today, today - Duration::days(1)] {
        for t in cfg.check_at.iter().rev() {
            if let Some(slot) = Local.from_local_datetime(&day.and_time(*t)).earliest() {
                if slot <= now {
                    return slot;
                }
            }
        }
    }
    now - Duration::days(1)
}

/// Следующая проверка по расписанию, позже `now`.
pub fn next_slot(cfg: &Config, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let today = now.date_naive();
    for day in [today, today + Duration::days(1)] {
        for t in &cfg.check_at {
            if let Some(slot) = Local.from_local_datetime(&day.and_time(*t)).earliest() {
                if slot > now {
                    return Some(slot);
                }
            }
        }
    }
    None
}

pub fn serve(app: Arc<App>, port: u16) -> Result<(), String> {
    let listener = TcpListener::bind(("0.0.0.0", port)).map_err(|e| format!("порт {port}: {e}"))?;
    println!("страница: http://localhost:{port}/");
    for stream in listener.incoming().flatten() {
        let app = app.clone();
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            handle(&app, stream);
        });
    }
    Ok(())
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > MAX_BODY {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return None;
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);

    let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect();
    Some(Request { method, path: path.to_string(), query, body })
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn json_ok(stream: &mut TcpStream, v: &Value) {
    respond(stream, "200 OK", "application/json; charset=utf-8", v.to_string().as_bytes());
}

fn json_err(stream: &mut TcpStream, status: &str, e: &str) {
    respond(
        stream,
        status,
        "application/json; charset=utf-8",
        json!({"error": e}).to_string().as_bytes(),
    );
}

fn state_json(app: &App) -> Value {
    let cfg = app.config();
    let st = check::load_state(&app.data);
    let now = Local::now();
    let prices: Vec<Value> = st["prices"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let mut v = v.clone();
                    v["key"] = json!(k);
                    v
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "config": cfg.to_json(),
        "max_per_day": MAX_CHECKS_PER_DAY,
        "checks_today": check::checks_today(&st),
        "checking": app.check_lock.try_lock().is_err(),
        "last_check": st["last_check"],
        "next_check": next_slot(&cfg, now).map(|t| t.to_rfc3339()),
        "last_error": st["last_error"],
        "prices": prices,
        "lows": st["lows"],
        "config_path": app.cfg_path.display().to_string(),
        "timetable": timetable::status_json(&cfg, &app.data, &app.tt),
    })
}

fn handle(app: &Arc<App>, mut stream: TcpStream) {
    let Some(req) = read_request(&mut stream) else {
        return;
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => respond(&mut stream, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes()),
        ("GET", "/favicon.ico") => respond(&mut stream, "200 OK", "image/x-icon", ICON),
        ("GET", "/api/state") => json_ok(&mut stream, &state_json(app)),
        ("GET", "/api/flights") => {
            let st = check::load_state(&app.data);
            json_ok(&mut stream, &timetable::flights(&app.config(), &app.data, &st));
        }
        ("GET", "/api/airports") => match api::airports(&app.data) {
            Ok(v) => json_ok(&mut stream, &v),
            Err(e) => json_err(&mut stream, "502 Bad Gateway", &e),
        },
        ("GET", "/api/routes") => match api::routes(&app.data, req.param("from").unwrap_or("")) {
            Ok(v) => json_ok(&mut stream, &v),
            Err(e) => json_err(&mut stream, "502 Bad Gateway", &e),
        },
        ("GET", "/api/history") => {
            let from = req.param("from").unwrap_or("").to_uppercase();
            let to = req.param("to").unwrap_or("").to_uppercase();
            json_ok(&mut stream, &check::history(&app.data, &from, &to));
        }
        ("POST", "/api/config") => {
            let parsed = serde_json::from_slice::<Value>(&req.body)
                .map_err(|e| format!("не JSON: {e}"))
                .and_then(|v| Config::from_json(&v));
            match parsed {
                Ok(mut cfg) => {
                    // Порт меняется только в файле руками и после перезапуска.
                    cfg.port = app.config().port;
                    match cfg.save(&app.cfg_path) {
                        Ok(()) => {
                            *app.cfg.lock().unwrap() = cfg;
                            // Новое направление - грузим сразу, а не после текущей догрузки.
                            start_load(app, true);
                            json_ok(&mut stream, &state_json(app));
                        }
                        Err(e) => json_err(&mut stream, "500 Internal Server Error", &e),
                    }
                }
                Err(e) => json_err(&mut stream, "400 Bad Request", &e),
            }
        }
        ("POST", "/api/check") => match app.run_check() {
            Ok(_) => json_ok(&mut stream, &state_json(app)),
            Err(e) => json_err(&mut stream, "409 Conflict", &e),
        },
        ("POST", "/api/load") => {
            start_load(app, true);
            json_ok(&mut stream, &state_json(app));
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain; charset=utf-8", "нет такой страницы".as_bytes()),
    }
}
