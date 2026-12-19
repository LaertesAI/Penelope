//! Cron schedules for factories: `MIN HOUR DOM MON DOW`.
//!
//! A schedule is five fields. Each field is a list of items separated by commas; an item is `*`, a number, a range
//! `1-5`, or one of these with a step: `*/15`, `1-10/3`, `5/10`. Month names `jan` to `dec` and day names `mon` to
//! `sun` work in place of numbers. Day of week 0 and 7 are Sunday. The parser refuses what no timer can follow: a
//! value out of range, a range that runs backwards, a day of month together with a day of week (cron fires on either,
//! systemd only on both), a date that no month has.
//!
//! The three renderers turn one schedule into the trigger of an operating-system timer: `systemd` gives the
//! `OnCalendar=` value, `launchd` the `StartCalendarInterval` array, `windows` the triggers of a Task Scheduler task.
//! launchd and Task Scheduler cannot express every schedule; they return an error that names the schedule and says
//! what to use instead.

use crate::i18n::{pick, Lang};

/// One item of a field.
#[derive(Clone, Debug, PartialEq)]
struct Item {
    lo: u32,
    hi: u32,
    step: u32,
    /// True for `*` and `*/n`.
    star: bool,
    /// The item as the schedule stores it: names turned into numbers.
    text: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Field {
    items: Vec<Item>,
    is_dow: bool,
}

impl Field {
    /// True for a plain `*`.
    fn is_star(&self) -> bool {
        self.items.len() == 1 && self.items[0].star && self.items[0].step == 1
    }

    /// The values the field selects, sorted, without duplicates. Day 7 is 0.
    fn values(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for item in &self.items {
            let mut v = item.lo;
            while v <= item.hi {
                out.push(if self.is_dow && v == 7 { 0 } else { v });
                v += item.step;
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The start and the step when the field is one item with a step and no end (`*/15`, `5/10`).
    fn lone_step(&self) -> Option<(u32, u32)> {
        match self.items.as_slice() {
            [item] if item.step > 1 && (item.star || !item.text.contains('-')) => Some((item.lo, item.step)),
            _ => None,
        }
    }

    fn text(&self) -> String {
        self.items.iter().map(|i| i.text.clone()).collect::<Vec<_>>().join(",")
    }
}

/// A parsed schedule.
#[derive(Clone, Debug, PartialEq)]
pub struct Cron {
    minute: Field,
    hour: Field,
    dom: Field,
    month: Field,
    dow: Field,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
/// Day names in the order of the week, Monday first, for the text of a schedule.
const WEEK: [u32; 7] = [1, 2, 3, 4, 5, 6, 0];

/// Day names in the order of the week, Monday first. systemd takes the English ones.
fn week_names(lang: Lang) -> [&'static str; 7] {
    pick(lang, ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"], ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"], ["lun", "mar", "mi\u{e9}", "jue", "vie", "s\u{e1}b", "dom"])
}

fn month_names(lang: Lang) -> [&'static str; 12] {
    pick(lang, ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"],
         ["Jan", "Feb", "M\u{e4}r", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov", "Dez"],
         ["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"])
}

fn number(word: &str, name: &str, kind: Kind) -> Result<u32, String> {
    let lower = word.to_ascii_lowercase();
    let named = match kind {
        Kind::Month => MONTHS.iter().position(|m| *m == lower).map(|i| i as u32 + 1),
        Kind::Dow => DAYS.iter().position(|d| *d == lower).map(|i| i as u32),
        _ => None,
    };
    if let Some(n) = named {
        return Ok(n);
    }
    if word.is_empty() || !word.chars().all(|c| c.is_ascii_digit()) || word.len() > 3 {
        return Err(format!("cron {} has {:?}, which is no number{}", name, word,
                           match kind { Kind::Month => " or month name", Kind::Dow => " or day name", _ => "" }));
    }
    word.parse().map_err(|_| format!("cron {} has {:?}, which is no number", name, word))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Minute,
    Hour,
    Dom,
    Month,
    Dow,
}

fn field(text: &str, name: &str, kind: Kind) -> Result<Field, String> {
    let (min, max) = match kind {
        Kind::Minute => (0, 59),
        Kind::Hour => (0, 23),
        Kind::Dom => (1, 31),
        Kind::Month => (1, 12),
        Kind::Dow => (0, 7),
    };
    let mut items = Vec::new();
    for raw in text.split(',') {
        if raw.is_empty() {
            return Err(format!("cron {} has an empty item in {:?}", name, text));
        }
        let (base, step) = match raw.split_once('/') {
            Some((b, s)) => {
                let n: u32 = s.parse().map_err(|_| format!("cron {} has the step {:?}, which is no number", name, s))?;
                if n == 0 {
                    return Err(format!("cron {} has the step 0 in {:?}", name, raw));
                }
                (b, Some(n))
            }
            None => (raw, None),
        };
        let item = if base == "*" {
            let n = step.unwrap_or(1);
            Item { lo: min, hi: if kind == Kind::Dow { 6 } else { max }, step: n, star: true,
                   text: if n == 1 { "*".to_string() } else { format!("*/{}", n) } }
        } else if let Some((a, b)) = base.split_once('-') {
            let (lo, hi) = (number(a, name, kind)?, number(b, name, kind)?);
            // `mon-sun` runs to 7, so the range does not fold back to 0
            let hi = if kind == Kind::Dow && hi == 0 && lo > 0 { 7 } else { hi };
            let n = step.unwrap_or(1);
            Item { lo, hi, step: n, star: false, text: if n == 1 { format!("{}-{}", lo, hi) } else { format!("{}-{}/{}", lo, hi, n) } }
        } else {
            let lo = number(base, name, kind)?;
            match step {
                Some(n) => Item { lo, hi: if kind == Kind::Dow { 6 } else { max }, step: n, star: false, text: format!("{}/{}", lo, n) },
                None => {
                    let shown = if kind == Kind::Dow && lo == 7 { 0 } else { lo };
                    Item { lo, hi: lo, step: 1, star: false, text: shown.to_string() }
                }
            }
        };
        if item.lo < min || item.hi > max {
            return Err(format!("cron {} is {} to {}, got {:?}", name, min, max, raw));
        }
        if item.lo > item.hi {
            return Err(format!("cron {} has the range {:?}, which runs backwards", name, raw));
        }
        items.push(item);
    }
    Ok(Field { items, is_dow: kind == Kind::Dow })
}

/// Reads `MIN HOUR DOM MON DOW`.
pub fn parse(text: &str) -> Result<Cron, String> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() == 1 && parts[0].starts_with('@') {
        return Err(format!("cron takes 5 fields MIN HOUR DOM MON DOW, not the shortcut {}. Write it out, for example 0 9 * * * for every day at 09:00.", parts[0]));
    }
    if parts.len() != 5 {
        return Err(format!("cron needs 5 fields MIN HOUR DOM MON DOW, got {}: {:?}", parts.len(), text.trim()));
    }
    let c = Cron {
        minute: field(parts[0], "minute", Kind::Minute)?,
        hour: field(parts[1], "hour", Kind::Hour)?,
        dom: field(parts[2], "day of month", Kind::Dom)?,
        month: field(parts[3], "month", Kind::Month)?,
        dow: field(parts[4], "day of week", Kind::Dow)?,
    };
    if !c.dom.is_star() && !c.dow.is_star() {
        return Err("cron has a day of month and a day of week. Cron runs on either, a systemd timer only on both. Give one of them and keep the other *.".to_string());
    }
    if !c.dom.is_star() {
        let longest = |m: u32| match m { 2 => 29, 4 | 6 | 9 | 11 => 30, _ => 31 };
        let months = c.month.values();
        if !c.dom.values().iter().any(|d| months.iter().any(|m| *d <= longest(*m))) {
            return Err(format!("cron never runs: no month in {:?} has day {:?}.", c.month.text(), c.dom.text()));
        }
    }
    Ok(c)
}

/// (year, month, day) of a day number since 1970-01-01.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

impl Cron {
    /// The schedule in its stored form: names are numbers, `*/1` is `*`, one space between the fields.
    pub fn canonical(&self) -> String {
        [&self.minute, &self.hour, &self.dom, &self.month, &self.dow].iter().map(|f| f.text()).collect::<Vec<_>>().join(" ")
    }

    /// The first minute after `from` (seconds since 1970 in the time zone the schedule is read in) that the schedule
    /// selects, as seconds in that zone. None when none comes within 8 years.
    pub fn next_after(&self, from: u64) -> Option<u64> {
        let (mins, hours, doms, months, dows) = (self.minute.values(), self.hour.values(), self.dom.values(), self.month.values(), self.dow.values());
        let mut t = from / 60 * 60 + 60;
        let end = t + 8 * 366 * 86_400;
        while t < end {
            let days = (t / 86_400) as i64;
            let (y, m, d) = civil(days);
            let _ = y;
            let dow = ((days + 4).rem_euclid(7)) as u32;
            let day_ok = months.contains(&m) && if !self.dom.is_star() { doms.contains(&d) } else if !self.dow.is_star() { dows.contains(&dow) || (dow == 0 && dows.contains(&7)) } else { true };
            if !day_ok { t = (days as u64 + 1) * 86_400; continue; }
            let (hour, minute) = ((t % 86_400 / 3600) as u32, (t % 3600 / 60) as u32);
            if !hours.contains(&hour) { t = t / 3600 * 3600 + 3600; continue; }
            if mins.contains(&minute) { return Some(t); }
            t += 60;
        }
        None
    }

    /// The minutes, hours, days of month, months and days of week the schedule selects.
    pub fn minutes(&self) -> Vec<u32> { self.minute.values() }
    pub fn hours(&self) -> Vec<u32> { self.hour.values() }

    /// A short text for the person: `Mon to Fri at 09:00`, `every 15 minutes`, `daily at 06:30, 18:30`.
    pub fn describe(&self) -> String {
        self.describe_in(Lang::En)
    }

    /// The same text in English, German or Spanish.
    pub fn describe_in(&self, lang: Lang) -> String {
        let (minutes, hours) = (self.minute.values(), self.hour.values());
        let at = |t: &str| pick(lang, format!("at {}", t), format!("um {}", t), format!("a las {}", t));
        let (time, every) = if self.hour.is_star() {
            let t = match (&self.minute.lone_step(), minutes.len()) {
                _ if self.minute.is_star() => pick(lang, "every minute".to_string(), "jede Minute".into(), "cada minuto".into()),
                (Some((_, n)), _) if 60 % n == 0 => pick(lang, format!("every {} minutes", n), format!("alle {} Minuten", n), format!("cada {} minutos", n)),
                (None, 1) if minutes[0] == 0 => pick(lang, "every hour on the hour".to_string(), "jede volle Stunde".into(), "cada hora en punto".into()),
                (None, 1) => pick(lang, format!("every hour at minute {:02}", minutes[0]), format!("jede Stunde zur Minute {:02}", minutes[0]), format!("cada hora en el minuto {:02}", minutes[0])),
                _ => pick(lang, format!("every hour at minutes {}", join(&minutes)), format!("jede Stunde zu den Minuten {}", join(&minutes)), format!("cada hora en los minutos {}", join(&minutes))),
            };
            (t, true)
        } else if minutes.len() == 1 {
            match self.hour.lone_step() {
                Some((_, n)) if self.hour.items[0].star && 24 % n == 0 => (pick(lang, format!("every {} hours at minute {:02}", n, minutes[0]), format!("alle {} Stunden zur Minute {:02}", n, minutes[0]),
                                                                  format!("cada {} horas en el minuto {:02}", n, minutes[0])), true),
                _ if hours.len() <= 4 => (at(&hours.iter().map(|h| format!("{:02}:{:02}", h, minutes[0])).collect::<Vec<_>>().join(", ")), false),
                _ => (pick(lang, format!("{} times a day at minute {:02}", hours.len(), minutes[0]), format!("{} Mal am Tag zur Minute {:02}", hours.len(), minutes[0]),
                           format!("{} veces al d\u{ed}a en el minuto {:02}", hours.len(), minutes[0])), false),
            }
        } else {
            (pick(lang, format!("at minutes {} of hours {}", join(&minutes), join(&hours)), format!("zu den Minuten {} der Stunden {}", join(&minutes), join(&hours)),
                  format!("en los minutos {} de las horas {}", join(&minutes), join(&hours))), false)
        };
        let mut days = String::new();
        if !self.dow.is_star() {
            days = week_text(&self.dow.values(), pick(lang, " to ", " bis ", " a "), ", ", &week_names(lang));
        } else if !self.dom.is_star() {
            let d = self.dom.values();
            days = format!("{} {}", match (lang, d.len() > 1) {
                (Lang::En, true) => "days", (Lang::En, false) => "day", (Lang::De, true) => "Tage", (Lang::De, false) => "Tag",
                (Lang::Es, true) => "d\u{ed}as", (Lang::Es, false) => "d\u{ed}a",
            }, join(&d));
        }
        let months = if self.month.is_star() { String::new() } else {
            let names = month_names(lang);
            format!(" {} {}", pick(lang, "in", "in", "en"), self.month.values().iter().map(|m| names[*m as usize - 1]).collect::<Vec<_>>().join(", "))
        };
        let lead = if !days.is_empty() { format!("{} ", days) } else if every { String::new() } else { pick(lang, "daily ".to_string(), "t\u{e4}glich ".into(), "cada d\u{ed}a ".into()) };
        format!("{}{}{}", lead, time, months)
    }

    /// The `OnCalendar=` value of a systemd timer: `Mon..Fri *-*-* 09:00:00`. systemd takes `START/STEP`, not `*/STEP`.
    pub fn systemd(&self) -> String {
        let part = |f: &Field| -> String {
            if f.is_star() {
                return "*".to_string();
            }
            // systemd refuses a step that leaves one value (`00/60`, `01/31`), and `*-01/5-01` loads but never elapses.
            // Those fields are written out as a list.
            if let Some((start, step)) = f.lone_step().filter(|_| f.values().len() > 1 && !std::ptr::eq(f, &self.month)) {
                return format!("{:02}/{}", start, step);
            }
            f.values().iter().map(|v| format!("{:02}", v)).collect::<Vec<_>>().join(",")
        };
        let dow = if self.dow.is_star() { String::new() } else { format!("{} ", week_text(&self.dow.values(), "..", ",", &week_names(Lang::En))) };
        format!("{}*-{}-{} {}:{}:00", dow, part(&self.month), part(&self.dom), part(&self.hour), part(&self.minute))
    }

    /// The `StartCalendarInterval` entry of a launchd plist. launchd runs a calendar interval at most once an hour in
    /// this form, so a schedule that fires several times an hour is refused.
    pub fn launchd(&self) -> Result<String, String> {
        let (minutes, hours) = (self.minute.values(), self.hour.values());
        if self.hour.is_star() && minutes.len() > 1 {
            return Err(format!("NOT created. launchd on macOS cannot run \"{}\": it fires more than once an hour. Use --every (for example --every 15m) or fixed hours.", self.canonical()));
        }
        let days: Vec<Option<(&str, u32)>> = if !self.dow.is_star() {
            self.dow.values().into_iter().map(|d| Some(("Weekday", d))).collect()
        } else if !self.dom.is_star() {
            self.dom.values().into_iter().map(|d| Some(("Day", d))).collect()
        } else {
            vec![None]
        };
        let months: Vec<Option<u32>> = if self.month.is_star() { vec![None] } else { self.month.values().into_iter().map(Some).collect() };
        let hours: Vec<Option<u32>> = if self.hour.is_star() { vec![None] } else { hours.into_iter().map(Some).collect() };
        let total = minutes.len() * hours.len() * days.len() * months.len();
        if total > 200 {
            return Err(format!("NOT created. \"{}\" needs {} launchd calendar entries, more than the 200 Penelope writes. Name fewer hours, days or months.", self.canonical(), total));
        }
        let mut dicts = String::new();
        for month in &months {
            for day in &days {
                for hour in &hours {
                    for minute in &minutes {
                        let mut d = String::from("    <dict>\n");
                        let mut key = |name: &str, v: u32| d.push_str(&format!("      <key>{}</key>\n      <integer>{}</integer>\n", name, v));
                        if let Some(m) = month { key("Month", *m); }
                        if let Some((name, v)) = day { key(name, *v); }
                        if let Some(h) = hour { key("Hour", *h); }
                        key("Minute", *minute);
                        d.push_str("    </dict>\n");
                        dicts.push_str(&d);
                    }
                }
            }
        }
        Ok(format!("  <key>StartCalendarInterval</key>\n  <array>\n{}  </array>\n", dicts))
    }

    /// The triggers of a Task Scheduler task, one `CalendarTrigger` per time of day. `date` is `YYYY-MM-DD`, the day
    /// the first trigger may start on. Task Scheduler has daily, weekly and monthly triggers with a time of day: a
    /// schedule with more than 24 times a day, or a weekday together with a month list, is refused.
    pub fn windows(&self, date: &str) -> Result<String, String> {
        let (minutes, hours) = (self.minute.values(), if self.hour.is_star() { (0..24).collect() } else { self.hour.values() });
        if minutes.len() * hours.len() > 24 {
            return Err(format!("NOT created. Task Scheduler cannot run \"{}\": it has {} times a day, and Penelope writes at most 24 triggers. Use --every (for example --every 15m) or fewer times.", self.canonical(), minutes.len() * hours.len()));
        }
        if !self.dow.is_star() && !self.month.is_star() {
            return Err(format!("NOT created. Task Scheduler cannot combine days of the week with a month list (\"{}\"). Use weekdays alone, or days of the month with months.", self.canonical()));
        }
        let day = |n: u32| ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"][n as usize % 7];
        let schedule = if !self.dow.is_star() {
            format!("      <ScheduleByWeek>\n        <DaysOfWeek>\n{}        </DaysOfWeek>\n        <WeeksInterval>1</WeeksInterval>\n      </ScheduleByWeek>\n",
                    self.dow.values().iter().map(|d| format!("          <{}/>\n", day(*d))).collect::<String>())
        } else if !self.dom.is_star() || !self.month.is_star() {
            let days: Vec<u32> = if self.dom.is_star() { (1..=31).collect() } else { self.dom.values() };
            let months: Vec<u32> = if self.month.is_star() { (1..=12).collect() } else { self.month.values() };
            let long = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
            format!("      <ScheduleByMonth>\n        <DaysOfMonth>\n{}        </DaysOfMonth>\n        <Months>\n{}        </Months>\n      </ScheduleByMonth>\n",
                    days.iter().map(|d| format!("          <Day>{}</Day>\n", d)).collect::<String>(),
                    months.iter().map(|m| format!("          <{}/>\n", long[*m as usize - 1])).collect::<String>())
        } else {
            "      <ScheduleByDay>\n        <DaysInterval>1</DaysInterval>\n      </ScheduleByDay>\n".to_string()
        };
        let mut out = String::new();
        for h in &hours {
            for m in &minutes {
                out.push_str(&format!("    <CalendarTrigger>\n      <StartBoundary>{}T{:02}:{:02}:00</StartBoundary>\n      <Enabled>true</Enabled>\n{}    </CalendarTrigger>\n", date, h, m, schedule));
            }
        }
        Ok(out)
    }
}

fn join(values: &[u32]) -> String {
    values.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", ")
}

/// Day numbers as names, Monday first. Three or more days in a row are one range: `Mon to Fri` or `Mon..Fri`.
fn week_text(days: &[u32], range: &str, list: &str, names: &[&str; 7]) -> String {
    let order: Vec<(usize, &str)> = WEEK.iter().enumerate().filter(|(_, n)| days.contains(n)).map(|(i, _)| (i, names[i])).collect();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < order.len() {
        let mut j = i;
        while j + 1 < order.len() && order[j + 1].0 == order[j].0 + 1 {
            j += 1;
        }
        if j - i >= 2 {
            parts.push(format!("{}{}{}", order[i].1, range, order[j].1));
        } else {
            parts.extend(order[i..=j].iter().map(|(_, n)| n.to_string()));
        }
        i = j + 1;
    }
    parts.join(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_that_systemd_cannot_follow_is_written_as_a_list() {
        // systemd-analyze: `*:00/60` and `01/31` fail to parse, `*-01/5-01` parses but never elapses.
        assert_eq!(parse("*/100 * * * *").unwrap().systemd(), "*-*-* *:00:00");
        assert_eq!(parse("0 */24 * * *").unwrap().systemd(), "*-*-* 00:00:00");
        assert_eq!(parse("0 0 */31 * *").unwrap().systemd(), "*-*-01 00:00:00");
        assert_eq!(parse("0 0 1 */5 *").unwrap().systemd(), "*-01,06,11-01 00:00:00");
        assert_eq!(parse("*/15 * * * *").unwrap().systemd(), "*-*-* *:00/15:00");
    }

    #[test]
    fn a_step_that_does_not_divide_the_hour_or_the_day_is_not_called_every_n() {
        // `*/45` fires at :00 and :45, `*/5` hours at 00, 05, 10, 15, 20: the gap after the last one is shorter.
        assert_eq!(parse("*/15 * * * *").unwrap().describe(), "every 15 minutes");
        assert_eq!(parse("0 */6 * * *").unwrap().describe(), "every 6 hours at minute 00");
        assert!(!parse("*/45 * * * *").unwrap().describe().contains("every 45 minutes"), "{}", parse("*/45 * * * *").unwrap().describe());
        assert!(!parse("0 */5 * * *").unwrap().describe().contains("every 5 hours"), "{}", parse("0 */5 * * *").unwrap().describe());
    }

    #[test]
    fn the_next_run_follows_the_calendar_and_skips_the_weekend() {
        let weekdays = parse("0 9 * * 1-5").unwrap();
        assert_eq!(weekdays.next_after(1_796_119_200), Some(1_796_202_000));          // Tue 10:00 -> Wed 09:00
        assert_eq!(weekdays.next_after(1_796_464_800), Some(1_796_634_000));          // Sat 10:00 -> Mon 09:00
        assert_eq!(parse("30 18 * * *").unwrap().next_after(1_796_119_200), Some(1_796_149_800));
        assert_eq!(parse("0 0 31 2 *").map(|c| c.next_after(0)).ok(), None);          // no February 31st: parse refuses it
    }

    #[test]
    fn a_schedule_is_stored_with_numbers_and_the_text_names_the_days() {
        for (input, stored, text) in [
            ("0 9 * * 1-5", "0 9 * * 1-5", "Mon to Fri at 09:00"),
            ("  0   9 * * mon-fri ", "0 9 * * 1-5", "Mon to Fri at 09:00"),
            ("*/15 * * * *", "*/15 * * * *", "every 15 minutes"),
            ("30 6,18 * * *", "30 6,18 * * *", "daily at 06:30, 18:30"),
            ("0 0 1,15 jan,jun *", "0 0 1,15 1,6 *", "days 1, 15 at 00:00 in Jan, Jun"),
            ("5 */2 * * sun", "5 */2 * * 0", "Sun every 2 hours at minute 05"),
            ("0 8 * * 7", "0 8 * * 0", "Sun at 08:00"),
            ("0 8 * * mon-sun", "0 8 * * 1-7", "Mon to Sun at 08:00"),
            ("0 8 * * 1,3,5", "0 8 * * 1,3,5", "Mon, Wed, Fri at 08:00"),
            ("0 * * * *", "0 * * * *", "every hour on the hour"),
            ("* * * * *", "* * * * *", "every minute"),
            ("0 9 * * */1", "0 9 * * *", "daily at 09:00"),
        ] {
            let c = parse(input).unwrap_or_else(|e| panic!("{}: {}", input, e));
            assert_eq!((c.canonical().as_str(), c.describe().as_str()), (stored, text), "{}", input);
        }
    }

    #[test]
    fn what_no_timer_can_follow_is_refused_with_the_reason() {
        for (input, part) in [
            ("0 9 * *", "5 fields"), ("0 9 * * * *", "5 fields"), ("@daily", "shortcut"), ("60 9 * * *", "minute is 0 to 59"),
            ("0 24 * * *", "hour is 0 to 23"), ("0 9 0 * *", "day of month is 1 to 31"), ("0 9 * 13 *", "month is 1 to 12"),
            ("0 9 * * 8", "day of week is 0 to 7"), ("0 9 * * 5-1", "backwards"), ("0 9 * * mox", "no number or day name"),
            ("*/0 * * * *", "step 0"), ("*/x * * * *", "no number"), ("0 9 1 * 1", "either"), ("0 9 31 feb *", "never runs"),
            ("0,,5 9 * * *", "empty item"), ("0 9 * ? *", "no number"),
        ] {
            let e = parse(input).unwrap_err();
            assert!(e.contains(part), "{}: {}", input, e);
        }
        assert!(parse("0 9 29 feb *").is_ok(), "a leap day exists");
    }

    #[test]
    fn systemd_gets_start_slash_step_and_day_ranges() {
        for (input, on_calendar) in [
            ("0 9 * * 1-5", "Mon..Fri *-*-* 09:00:00"),
            ("0 9 * * *", "*-*-* 09:00:00"),
            ("*/15 * * * *", "*-*-* *:00/15:00"),
            ("*/10 */6 * * *", "*-*-* 00/6:00/10:00"),
            ("30 6,18 * * 1,3,5", "Mon,Wed,Fri *-*-* 06,18:30:00"),
            ("0 0 1,15 1,6 *", "*-01,06-01,15 00:00:00"),
            ("0 0 1/2 * *", "*-*-01/2 00:00:00"),
            ("0 0 * 3/3 *", "*-03,06,09,12-* 00:00:00"),   // month steps are listed: systemd loops forever on `*-01/5-01`
            ("0 8 * * sun", "Sun *-*-* 08:00:00"),
            ("0 8 * * 0,6", "Sat,Sun *-*-* 08:00:00"),
            ("10-50/20 9 * * *", "*-*-* 09:10,30,50:00"),
            ("* * * * *", "*-*-* *:*:00"),
        ] {
            assert_eq!(parse(input).unwrap().systemd(), on_calendar, "{}", input);
        }
    }

    #[test]
    fn launchd_expands_lists_and_refuses_what_fires_more_than_hourly() {
        let c = parse("30 9 * * 1-5").unwrap();
        let xml = c.launchd().unwrap();
        assert_eq!(xml.matches("<dict>").count(), 5);
        assert!(xml.starts_with("  <key>StartCalendarInterval</key>\n  <array>\n") && xml.contains("<key>Weekday</key>\n      <integer>5</integer>")
                && xml.contains("<key>Hour</key>\n      <integer>9</integer>") && xml.contains("<key>Minute</key>\n      <integer>30</integer>"), "{}", xml);
        let two = parse("0 6,18 1 jan,jul *").unwrap().launchd().unwrap();
        assert_eq!(two.matches("<dict>").count(), 4, "2 months x 2 hours");
        assert!(two.contains("<key>Month</key>") && two.contains("<key>Day</key>"), "{}", two);
        let hourly = parse("15 * * * *").unwrap().launchd().unwrap();
        assert!(hourly.contains("<key>Minute</key>\n      <integer>15</integer>") && !hourly.contains("<key>Hour</key>"), "{}", hourly);
        for fast in ["*/15 * * * *", "0,30 * * * *", "* * * * *"] {
            let e = parse(fast).unwrap().launchd().unwrap_err();
            assert!(e.contains("more than once an hour") && e.contains("--every"), "{}: {}", fast, e);
        }
        let e = parse("0-59/5 0-23 1-28 * *").unwrap().launchd().unwrap_err();
        assert!(e.contains("more than the 200"), "{}", e);
    }

    #[test]
    fn task_scheduler_gets_daily_weekly_and_monthly_triggers_and_refuses_the_rest() {
        let daily = parse("0 9 * * *").unwrap().windows("2026-11-29").unwrap();
        assert_eq!(daily.matches("<CalendarTrigger>").count(), 1);
        assert!(daily.contains("2026-11-29T09:00:00") && daily.contains("<ScheduleByDay>"), "{}", daily);
        let weekly = parse("30 7,19 * * mon-wed").unwrap().windows("2026-11-29").unwrap();
        assert_eq!(weekly.matches("<CalendarTrigger>").count(), 2);
        assert!(weekly.contains("<ScheduleByWeek>") && weekly.contains("<Monday/>") && weekly.contains("<Wednesday/>") && !weekly.contains("<Thursday/>")
                && weekly.contains("T07:30:00") && weekly.contains("T19:30:00") && weekly.contains("<WeeksInterval>1</WeeksInterval>"), "{}", weekly);
        let monthly = parse("0 6 1,15 jan,jul *").unwrap().windows("2026-11-29").unwrap();
        assert!(monthly.contains("<ScheduleByMonth>") && monthly.contains("<Day>15</Day>") && monthly.contains("<January/>") && monthly.contains("<July/>")
                && !monthly.contains("<March/>"), "{}", monthly);
        let by_month = parse("0 6 * 12 *").unwrap().windows("2026-11-29").unwrap();
        assert!(by_month.contains("<Day>31</Day>") && by_month.contains("<December/>") && !by_month.contains("<January/>"), "{}", by_month);
        let every_two_hours = parse("0 */2 * * *").unwrap().windows("2026-11-29").unwrap();
        assert_eq!(every_two_hours.matches("<CalendarTrigger>").count(), 12);
        let e = parse("*/15 * * * *").unwrap().windows("2026-11-29").unwrap_err();
        assert!(e.contains("96 times a day") && e.contains("--every"), "{}", e);
        let e = parse("0 9 * jan mon").unwrap().windows("2026-11-29").unwrap_err();
        assert!(e.contains("days of the week with a month list"), "{}", e);
    }
}
