//! Utilitários de agendamento para mensagens futuras (`/agendar` ou modal)
//! e tarefas recorrentes de IA (`/schedule`) com permissões explícitas de
//! leitura (`read_chats`) e escrita (`write_chats`).
//!
//! Implementação pura em Rust (sem dependências extras) usando `crate::local_tm`
//! para máxima portabilidade entre Linux, macOS e Windows.

/// Converte uma string de horário humano em timestamp Unix (segundos).
///
/// Formatos aceitos:
/// - `+15m`, `+2h`, `+1d` (relativo a agora)
/// - `HH:MM` (hoje, ou amanhã se já passou)
/// - `YYYY-MM-DD HH:MM` ou `DD/MM/YYYY HH:MM`
pub fn parse_schedule_datetime(raw: &str, now_ts: i64) -> Result<i64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("Informe um horário (ex.: 18:30, +30m ou 2027-01-15 09:00)".into());
    }
    if let Some(rel) = s.strip_prefix('+') {
        let secs = parse_duration_secs(rel)?;
        return Ok(now_ts + secs);
    }
    if let Some((hh, mm)) = parse_hhmm(s) {
        let tm = crate::local_tm(now_ts);
        let cur_secs =
            i64::from(tm.tm_hour) * 3600 + i64::from(tm.tm_min) * 60 + now_ts.rem_euclid(60);
        let target_secs = i64::from(hh) * 3600 + i64::from(mm) * 60;
        let mut delta = target_secs - cur_secs;
        if delta <= 0 {
            delta += 86_400;
        }
        return Ok(now_ts + delta);
    }
    // YYYY-MM-DD HH:MM ou DD/MM/YYYY HH:MM
    if let Some((date_part, time_part)) = s.split_once([' ', 'T']) {
        if let Some((hh, mm)) = parse_hhmm(time_part.trim()) {
            if let Some((y, m, d)) = parse_ymd(date_part.trim()) {
                let target_days = days_from_civil(y, m, d);
                let tm = crate::local_tm(now_ts);
                let now_days = days_from_civil(
                    i64::from(tm.tm_year) + 1900,
                    i64::from(tm.tm_mon) + 1,
                    i64::from(tm.tm_mday),
                );
                let cur_secs = i64::from(tm.tm_hour) * 3600
                    + i64::from(tm.tm_min) * 60
                    + now_ts.rem_euclid(60);
                let target_secs = i64::from(hh) * 3600 + i64::from(mm) * 60;
                let delta = (target_days - now_days) * 86_400 + (target_secs - cur_secs);
                if delta <= 0 {
                    return Err(
                        "O horário escolhido já passou. Informe uma data/hora futura.".into(),
                    );
                }
                return Ok(now_ts + delta);
            }
        }
    }
    Err(format!(
        "Horário inválido '{s}'. Use HH:MM, +30m, +2h ou YYYY-MM-DD HH:MM"
    ))
}

fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.split_once(':')?;
    let hh: u32 = h.trim().parse().ok()?;
    let mm: u32 = m.trim().parse().ok()?;
    if hh < 24 && mm < 60 {
        Some((hh, mm))
    } else {
        None
    }
}

fn parse_ymd(s: &str) -> Option<(i64, i64, i64)> {
    if s.contains('-') {
        let mut it = s.split('-');
        let y: i64 = it.next()?.parse().ok()?;
        let m: i64 = it.next()?.parse().ok()?;
        let d: i64 = it.next()?.parse().ok()?;
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            return Some((y, m, d));
        }
    } else if s.contains('/') {
        let mut it = s.split('/');
        let d: i64 = it.next()?.parse().ok()?;
        let m: i64 = it.next()?.parse().ok()?;
        let y: i64 = it.next()?.parse().ok()?;
        if (1..=12).contains(&m) && (1..=31).contains(&d) {
            return Some((y, m, d));
        }
    }
    None
}

/// Algoritmo de Howard Hinnant para converter data civil em dias desde epoch.
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Converte um intervalo recorrente (ex.: `diario`, `horario`, `semanal`, `30m`, `6h`, `1d`)
/// em segundos (mínimo 60s).
pub fn parse_interval_secs(raw: &str) -> Result<(String, i64), String> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "" | "diario" | "diário" | "daily" | "1d" | "24h" => Ok(("diário".into(), 86_400)),
        "horario" | "horário" | "hourly" | "1h" => Ok(("a cada 1h".into(), 3_600)),
        "semanal" | "weekly" | "7d" => Ok(("semanal".into(), 604_800)),
        other => {
            let secs = parse_duration_secs(other)?;
            Ok((other.to_string(), secs.max(60)))
        }
    }
}

fn parse_duration_secs(raw: &str) -> Result<i64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.len() < 2 {
        return Err(format!("Duração inválida '{raw}' (use ex.: 15m, 2h, 1d)"));
    }
    let (num_str, unit) = s.split_at(s.len() - 1);
    let n: i64 = num_str
        .parse()
        .map_err(|_| format!("Duração inválida '{raw}' (use ex.: 15m, 2h, 1d)"))?;
    if n <= 0 {
        return Err("Duração deve ser maior que zero".into());
    }
    let mult = match unit {
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        "s" => 1,
        _ => return Err(format!("Unidade '{unit}' inválida (use m, h ou d)")),
    };
    Ok(n.saturating_mul(mult))
}

/// Formata um timestamp Unix em `DD/MM HH:MM` no fuso local.
pub fn format_local_ts(ts: i64) -> String {
    if ts <= 0 {
        return "—".into();
    }
    let tm = crate::local_tm(ts);
    format!(
        "{:02}/{:02} {:02}:{:02}",
        tm.tm_mday,
        tm.tm_mon + 1,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn parse_relativo_e_intervalos() {
        let now = 1_700_000_000;
        assert_eq!(parse_schedule_datetime("+15m", now).unwrap(), now + 900);
        assert_eq!(parse_schedule_datetime("+2h", now).unwrap(), now + 7_200);
        assert_eq!(parse_interval_secs("diario").unwrap().1, 86_400);
        assert_eq!(parse_interval_secs("6h").unwrap().1, 21_600);
        assert!(parse_interval_secs("invalido").is_err());
    }
}
