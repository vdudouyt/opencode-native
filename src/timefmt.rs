//! Safe local HH:MM formatting for transcript timestamps.
//!
//! No unsafe libc calls: the local UTC offset is read from the standard TZif
//! `/etc/localtime` file (v1/v2/v3), or a fixed `TZ=UTC±N` style value; if no
//! zoneinfo data is available we fall back to UTC. Missing/zero timestamps are
//! omitted rather than showing a fabricated 00:00.

use std::fs;

/// Format an epoch-millisecond timestamp as local `HH:MM`.
/// Returns `None` for missing/zero/nonsensical timestamps.
pub fn format_hhmm(created_ms: i64) -> Option<String> {
    if created_ms <= 0 {
        return None;
    }
    Some(format_hhmm_with_offset(
        created_ms,
        local_utc_offset_minutes(),
    ))
}

/// Deterministic formatter for tests/fallbacks: `offset_minutes` east of UTC.
pub fn format_hhmm_with_offset(created_ms: i64, offset_minutes: i32) -> String {
    let total_minutes = created_ms.div_euclid(60_000) + i64::from(offset_minutes);
    let minute_of_day = total_minutes.rem_euclid(24 * 60);
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

fn local_utc_offset_minutes() -> i32 {
    if let Ok(tz) = std::env::var("TZ") {
        if let Some(offset) = fixed_tz_offset(&tz) {
            return offset;
        }
        let zone = tz.trim_start_matches(':');
        if !zone.is_empty()
            && let Some(offset) = zoneinfo_offset(zone)
        {
            return offset;
        }
    }
    zoneinfo_bytes_offset(&fs::read("/etc/localtime").ok()).unwrap_or(0)
}

fn fixed_tz_offset(tz: &str) -> Option<i32> {
    let raw = tz.trim();
    for prefix in ["UTC", "GMT"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some(0);
            }
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let mut parts = rest[1..].split(':');
            let hours: i32 = parts.next()?.parse().ok()?;
            let minutes: i32 = parts.next().unwrap_or("0").parse().ok()?;
            let total = hours.checked_mul(60)?.checked_add(minutes)?;
            return Some(sign * total);
        }
    }
    None
}

fn zoneinfo_offset(zone: &str) -> Option<i32> {
    let bytes = fs::read(format!("/usr/share/zoneinfo/{zone}")).ok()?;
    zoneinfo_bytes_offset(&Some(bytes))
}

fn now_epoch_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

fn be_u32(data: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(off..off + 4)?.try_into().ok()?))
}
fn be_i32(data: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_be_bytes(data.get(off..off + 4)?.try_into().ok()?))
}
fn be_i64(data: &[u8], off: usize) -> Option<i64> {
    Some(i64::from_be_bytes(data.get(off..off + 8)?.try_into().ok()?))
}

/// Parse TZif v1/v2/v3 and return the active UTC offset in minutes at `now`.
fn zoneinfo_bytes_offset(data: &Option<Vec<u8>>) -> Option<i32> {
    let data = data.as_deref()?;
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let counts = |base: usize| -> Option<[usize; 6]> {
        Some([
            be_u32(data, base + 20)? as usize,
            be_u32(data, base + 24)? as usize,
            be_u32(data, base + 28)? as usize,
            be_u32(data, base + 32)? as usize,
            be_u32(data, base + 36)? as usize,
            be_u32(data, base + 40)? as usize,
        ])
    };
    let [isgmt1, isstd1, leap1, time1, type1, char1] = counts(0)?;
    let v1_size = time1
        .checked_mul(5)?
        .checked_add(type1.checked_mul(6)?)?
        .checked_add(char1)?
        .checked_add(leap1.checked_mul(8)?)?
        .checked_add(isstd1)?
        .checked_add(isgmt1)?;
    let mut base = 44usize;
    let (timecnt, typecnt, header2) = if version == b'2' || version == b'3' {
        base = base.checked_add(v1_size)?;
        if data.get(base..base + 4)? != b"TZif" {
            return None;
        }
        let c = counts(base)?;
        (c[3], c[4], base + 44)
    } else {
        (time1, type1, 44)
    };
    if typecnt == 0 {
        return None;
    }
    let times_end =
        header2.checked_add(timecnt.checked_mul(if version == b'2' || version == b'3' {
            8
        } else {
            4
        })?)?;
    let indices_start = times_end;
    let indices_end = indices_start.checked_add(timecnt)?;
    let types_start = indices_end;
    let now = now_epoch_seconds();
    let mut chosen_type = 0usize;
    if timecnt > 0 {
        if version == b'2' || version == b'3' {
            for i in 0..timecnt {
                let t = be_i64(data, header2 + i * 8)?;
                if t <= now {
                    chosen_type = *data.get(indices_start + i)? as usize;
                }
            }
        } else {
            for i in 0..timecnt {
                let t = be_i32(data, header2 + i * 4)? as i64;
                if t <= now {
                    chosen_type = *data.get(indices_start + i)? as usize;
                }
            }
        }
    }
    if chosen_type >= typecnt {
        return None;
    }
    // If there were no transitions yet, prefer the first non-DST type.
    if timecnt == 0 || chosen_type == 0 {
        for i in 0..typecnt {
            let isdst = *data.get(types_start + i * 6 + 4)? != 0;
            if !isdst {
                chosen_type = i;
                break;
            }
        }
    }
    let utoff = be_i32(data, types_start + chosen_type * 6)?;
    Some(utoff / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hhmm_formats_with_offset_and_omits_missing_or_zero() {
        assert_eq!(format_hhmm(0), None);
        assert_eq!(format_hhmm(-5), None);
        assert_eq!(format_hhmm_with_offset(0, 0), "00:00");
        // 2026-12-19 13:32:00 UTC
        let ts = 1_797_687_120_000;
        assert_eq!(format_hhmm_with_offset(ts, 60), "14:32");
        assert_eq!(format_hhmm_with_offset(ts, 0), "13:32");
        assert_eq!(format_hhmm_with_offset(ts, -300), "08:32");
        // Day rollover in both directions.
        assert_eq!(format_hhmm_with_offset(ts, 1200), "09:32");
        assert_eq!(format_hhmm_with_offset(ts, -1200), "17:32");
        // Local current timestamp is either absent or a valid HH:MM.
        let now_ms = crate::state::now_ms();
        let local = format_hhmm(now_ms).expect("current timestamp formats");
        let bytes = local.as_bytes();
        assert_eq!(bytes.len(), 5);
        assert_eq!(bytes[2], b':');
        assert!(bytes[0..2].iter().all(u8::is_ascii_digit));
        assert!(bytes[3..5].iter().all(u8::is_ascii_digit));
    }

    #[test]
    fn fixed_tz_and_tzif_parser_handle_offsets() {
        assert_eq!(fixed_tz_offset("UTC"), Some(0));
        assert_eq!(fixed_tz_offset("GMT+2"), Some(120));
        assert_eq!(fixed_tz_offset("UTC-5:30"), Some(-330));
        assert_eq!(fixed_tz_offset("Europe/Paris"), None);
        // build a tiny v1 TZif with one non-DST type utoff=3600
        let mut data = vec![0u8; 44];
        data[0..4].copy_from_slice(b"TZif");
        data[20..24].copy_from_slice(&0u32.to_be_bytes()); // isgmt
        data[24..28].copy_from_slice(&0u32.to_be_bytes()); // isstd
        data[28..32].copy_from_slice(&0u32.to_be_bytes()); // leap
        data[32..36].copy_from_slice(&0u32.to_be_bytes()); // timecnt
        data[36..40].copy_from_slice(&1u32.to_be_bytes()); // typecnt
        data[40..44].copy_from_slice(&0u32.to_be_bytes()); // charcnt
        data.extend_from_slice(&3600i32.to_be_bytes());
        data.push(0); // isdst false
        data.push(0); // abbrind
        assert_eq!(zoneinfo_bytes_offset(&Some(data)), Some(60));
        assert_eq!(zoneinfo_bytes_offset(&None), None);
    }
}
