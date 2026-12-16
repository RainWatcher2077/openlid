//! One-shot session selection. The runtime, not AppKit, owns the deadline.
use crate::i18n::{is_zh, tr};
use chrono::{DateTime, Duration, Local};
use objc2_app_kit::{NSAlert, NSApplication, NSTextField};
use objc2_foundation::{ns_string, MainThreadMarker, NSSize, NSString};

pub const CUSTOM: isize = -1;
pub const UNTIL: isize = -2;
pub const ENTRIES: &[(isize, &str, &str)] = &[
    (15, "15 minutes", "15 分钟"),
    (30, "30 minutes", "30 分钟"),
    (60, "1 hour", "1 小时"),
    (120, "2 hours", "2 小时"),
    (240, "4 hours", "4 小时"),
    (CUSTOM, "Custom duration…", "自定义时长…"),
    (UNTIL, "Until a specific time…", "指定结束时间…"),
    (0, "No time limit", "不限时"),
];

fn parse_input(now: DateTime<Local>, input: &str, until: bool) -> Option<DateTime<Local>> {
    let input = input.trim();
    if until {
        return crate::cli::parse_until_at(now, input).ok();
    }
    let minutes = input
        .parse::<i64>()
        .ok()
        .filter(|m| (1..=10080).contains(m))?;
    now.checked_add_signed(Duration::minutes(minutes))
}

/// Cancel (including Escape) leaves the current session untouched.
pub fn prompt(mtm: MainThreadMarker, until: bool) -> Option<DateTime<Local>> {
    let (title, hint, placeholder, error) = if until {
        (
            tr("End at a specific time", "指定结束时间"),
            tr(
                "Enter a 24-hour time. If it has passed, the timer ends tomorrow.",
                "请输入 24 小时时刻。若今天的这个时间已过，将在明天结束。",
            ),
            "23:00",
            tr(
                "Enter a valid local time, e.g. 23:00.",
                "请输入有效的本地时间，例如 23:00。",
            ),
        )
    } else {
        (
            tr("Custom countdown", "自定义倒计时"),
            tr(
                "Enter minutes (1–10,080). Normal sleep resumes when the timer ends.",
                "输入 1 至 10080 之间的整数分钟数。倒计时结束后，Mac 将恢复正常睡眠设置。",
            ),
            "45",
            tr(
                "Enter a whole number of minutes from 1 to 10,080.",
                "请输入 1 至 10080 之间的整数分钟数。",
            ),
        )
    };
    NSApplication::sharedApplication(mtm).activate();
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(hint));
    let input = NSTextField::textFieldWithString(ns_string!(""), mtm);
    input.setFrameSize(NSSize::new(260., 24.));
    input.setPlaceholderString(Some(&NSString::from_str(placeholder)));
    alert.setAccessoryView(Some(&input));
    alert.addButtonWithTitle(&NSString::from_str(tr("Start", "开始")));
    alert
        .addButtonWithTitle(&NSString::from_str(tr("Cancel", "取消")))
        .setKeyEquivalent(ns_string!("\u{1b}"));
    alert.window().setInitialFirstResponder(Some(&input));
    while alert.runModal() == 1000 {
        if let Some(at) = parse_input(Local::now(), &input.stringValue().to_string(), until) {
            return Some(at);
        }
        alert.setInformativeText(&NSString::from_str(error));
        // SAFETY: no sender, and this dialog runs on the AppKit main thread.
        unsafe { input.selectText(None) };
    }
    None
}

pub fn remaining(at: DateTime<Local>, now: DateTime<Local>) -> i64 {
    ((at - now).num_milliseconds().max(0) + 59999) / 60000
}

pub fn summary(at: DateTime<Local>, now: DateTime<Local>) -> String {
    let minutes = remaining(at, now);
    let time = if at.date_naive() == now.date_naive() {
        at.format("%H:%M").to_string()
    } else {
        at.format("%m/%d %H:%M").to_string()
    };
    if is_zh() {
        format!("剩余 {minutes} 分钟 · {time} 结束")
    } else {
        format!("{minutes} min left · Ends at {time}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};

    #[test]
    fn duration_bounds_and_rounding() {
        let now = Local::now();
        for bad in [
            "",
            "0",
            "-1",
            "10081",
            "1.5",
            "30m",
            "9999999999999999999999",
        ] {
            assert!(parse_input(now, bad, false).is_none());
        }
        let at = parse_input(now, " 45 ", false).unwrap();
        assert_eq!(at - now, Duration::minutes(45));
        assert_eq!(remaining(at, now + Duration::milliseconds(1)), 45);
        assert_eq!(remaining(at, now + Duration::minutes(1)), 44);
        assert_eq!(remaining(at, at - Duration::seconds(1)), 1);
        assert_eq!(remaining(at, at + Duration::minutes(1)), 0);
        assert_eq!(
            remaining(parse_input(now, "10080", false).unwrap(), now),
            10080
        );
    }

    #[test]
    fn clock_rolls_past_times_to_tomorrow() {
        let now = Local.with_ymd_and_hms(2026, 12, 16, 23, 59, 30).unwrap();
        let at = parse_input(now, "00:15", true).unwrap();
        assert_eq!(at.date_naive(), now.date_naive().succ_opt().unwrap());
        assert_eq!((at.hour(), at.minute()), (0, 15));
        assert!(parse_input(now, "25:70", true).is_none());
        assert!(summary(at, now).contains("12/17 00:15"));
    }
}
