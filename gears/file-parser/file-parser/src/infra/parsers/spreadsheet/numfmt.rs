//! Which Excel number formats display a number as a date, time or duration.
//!
//! An XLSX cell stores a date as a plain number; only its style's number format
//! says it is a date. Built-in formats are known by id; custom ones are
//! classified from their format code.

/// How a numeric cell is displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Number,
    Date,
    DateTime,
    Time,
    /// Elapsed time (`[h]:mm:ss`): not wrapped at 24 hours.
    Duration,
}

/// A number format: the kind of each of its sections and the conditions that
/// pick one. Excel shows a value through one section, chosen by the value, so
/// the kind is only known once the value is (see [`Format::kind`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Format {
    /// The numeric sections (a fourth one, for text, is not kept).
    sections: [Section; 3],
    count: usize,
    /// A built-in id that is a date in some locales and a time in others.
    date_or_time: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Section {
    kind: Kind,
    condition: Option<Condition>,
}

/// A section condition (`[>=100]`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Condition {
    op: Op,
    value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl Condition {
    #[expect(
        clippy::float_cmp,
        reason = "Excel compares the value with the condition exactly"
    )]
    fn holds(self, value: f64) -> bool {
        match self.op {
            Op::Lt => value < self.value,
            Op::Le => value <= self.value,
            Op::Gt => value > self.value,
            Op::Ge => value >= self.value,
            Op::Eq => value == self.value,
            Op::Ne => value != self.value,
        }
    }
}

impl Format {
    fn single(kind: Kind) -> Self {
        let section = Section {
            kind,
            condition: None,
        };
        Self {
            sections: [section; 3],
            count: 1,
            date_or_time: false,
        }
    }

    /// How `value` is shown: through the section its conditions pick, or by
    /// sign when there are none (positive and zero; negative; zero).
    pub(super) fn kind(&self, value: f64) -> Kind {
        if self.date_or_time {
            // The locale that settles these ids is not in the file. A time
            // of day is a fraction below one and a date a whole number; any
            // other value keeps its serial rather than guess.
            return if (0.0..1.0).contains(&value) && value != 0.0 {
                Kind::Time
            } else if value >= 1.0 && value.fract() == 0.0 {
                Kind::Date
            } else {
                Kind::Number
            };
        }
        let sections = self.sections.get(..self.count).unwrap_or_default();
        let index = if sections.iter().any(|s| s.condition.is_some()) {
            sections
                .iter()
                .position(|s| s.condition.is_none_or(|c| c.holds(value)))
        } else {
            Some(match sections.len() {
                0 | 1 => 0,
                2 => usize::from(value < 0.0),
                _ if value > 0.0 => 0,
                _ if value < 0.0 => 1,
                _ => 2,
            })
        };
        // A value no condition takes is shown as a number.
        index
            .and_then(|i| sections.get(i))
            .map_or(Kind::Number, |s| s.kind)
    }
}

/// The built-in number format `id` (ECMA-376 Part 1, 18.8.30, plus the East
/// Asian ids Excel ships). Ids 34, 35, 55 and 56 are dates in Japanese and
/// Korean and times in Chinese.
pub(super) fn builtin(id: u32) -> Format {
    let kind = match id {
        34 | 35 | 55 | 56 => {
            return Format {
                date_or_time: true,
                ..Format::single(Kind::Number)
            };
        }
        // 71 to 81: the Thai date and time formats.
        14..=17 | 27..=31 | 36 | 50..=54 | 57 | 58 | 71..=74 | 81 => Kind::Date,
        18..=21 | 32 | 33 | 45 | 47 | 75 | 76 | 78 | 80 => Kind::Time,
        22 | 77 => Kind::DateTime,
        46 | 79 => Kind::Duration,
        _ => Kind::Number,
    };
    Format::single(kind)
}

/// A custom format code, each of its numeric sections judged on its own.
pub(super) fn classify(code: &str) -> Format {
    let mut format = Format::single(Kind::Number);
    format.count = 0;
    for (slot, section) in format.sections.iter_mut().zip(sections(code)) {
        *slot = classify_section(section);
        format.count += 1;
    }
    format.count = format.count.max(1);
    format
}

fn classify_section(section: &str) -> Section {
    let scan = scan(section);
    let kind = if section.trim().eq_ignore_ascii_case("general") {
        Kind::Number
    } else {
        let (date, time) = resolve(&scan.tokens, scan.twelve_hour);
        if scan.elapsed {
            Kind::Duration
        } else if date && time {
            Kind::DateTime
        } else if date {
            Kind::Date
        } else if time {
            Kind::Time
        } else {
            Kind::Number
        }
    };
    Section {
        kind,
        condition: scan.condition,
    }
}

/// A bracketed condition (`>=1`, `<>0`), if `inner` is one.
fn condition(inner: &str) -> Option<Condition> {
    let inner = inner.trim();
    let (op, rest) = [
        ("<=", Op::Le),
        (">=", Op::Ge),
        ("<>", Op::Ne),
        ("<", Op::Lt),
        (">", Op::Gt),
        ("=", Op::Eq),
    ]
    .into_iter()
    .find_map(|(text, op)| inner.strip_prefix(text).map(|rest| (op, rest)))?;
    let value = rest.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
    Some(Condition { op, value })
}

/// What a format section contains, literals and brackets aside.
struct Scan {
    /// `[h]`, `[mm]` or `[ss]`: elapsed time.
    elapsed: bool,
    /// `AM/PM` or `A/P`.
    twelve_hour: bool,
    /// Date and time letters in order, runs collapsed (`yyyy` -> `y`).
    tokens: Vec<char>,
    /// The section's condition (`[>=1]`), if it has one.
    condition: Option<Condition>,
}

fn scan(section: &str) -> Scan {
    let mut out = Scan {
        elapsed: false,
        twelve_hour: false,
        tokens: Vec::new(),
        condition: None,
    };
    let mut chars = section.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            // Literal text, escaped character, padding and fill.
            '"' => {
                for (_, d) in chars.by_ref() {
                    if d == '"' {
                        break;
                    }
                }
            }
            '\\' | '_' | '*' => {
                chars.next();
            }
            // Colours, conditions and locale ids are not part of the pattern.
            '[' => {
                let mut inner = String::new();
                for (_, d) in chars.by_ref() {
                    if d == ']' {
                        break;
                    }
                    inner.push(d.to_ascii_lowercase());
                }
                if !inner.is_empty() && inner.chars().all(|d| matches!(d, 'h' | 'm' | 's')) {
                    out.elapsed = true;
                } else if out.condition.is_none() {
                    out.condition = condition(&inner);
                }
            }
            'y' | 'Y' | 'd' | 'D' | 'h' | 'H' | 's' | 'S' | 'm' | 'M' => {
                let c = c.to_ascii_lowercase();
                if out.tokens.last() != Some(&c) {
                    out.tokens.push(c);
                }
            }
            // The letters of `AM/PM` and `A/P` are not date tokens (the `M`
            // of `AM/PM` is no month).
            'a' | 'A' => {
                let rest = &section.as_bytes()[i..];
                let skip = if starts_with_ignore_case(rest, b"AM/PM") {
                    4
                } else if starts_with_ignore_case(rest, b"A/P") {
                    2
                } else {
                    0
                };
                if skip > 0 {
                    out.twelve_hour = true;
                    for _ in 0..skip {
                        chars.next();
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether the tokens show a date and a time. `m` is minutes right after
/// hours or right before seconds, otherwise months.
fn resolve(tokens: &[char], twelve_hour: bool) -> (bool, bool) {
    let mut date = false;
    let mut time = twelve_hour;
    for (i, &t) in tokens.iter().enumerate() {
        match t {
            'y' | 'd' => date = true,
            'h' | 's' => time = true,
            _ => {
                let after_hour = i > 0 && tokens[i - 1] == 'h';
                let before_second = tokens.get(i + 1) == Some(&'s');
                if after_hour || before_second {
                    time = true;
                } else {
                    date = true;
                }
            }
        }
    }
    (date, time)
}

fn starts_with_ignore_case(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// The sections of a format code, split at unquoted `;`.
fn sections(code: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(code);
    std::iter::from_fn(move || {
        let text = rest?;
        let mut quoted = false;
        let mut escaped = false;
        for (i, c) in text.char_indices() {
            match c {
                _ if escaped => escaped = false,
                // A backslash escapes the next character, and padding (`_`)
                // and fill (`*`) take it as their argument, as `scan` reads
                // them: `0_";yyyy` has no quote.
                '\\' | '_' | '*' if !quoted => escaped = true,
                '"' => quoted = !quoted,
                ';' if !quoted => {
                    rest = text.get(i + 1..);
                    return text.get(..i);
                }
                _ => {}
            }
        }
        rest = None;
        Some(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kind a positive value is shown as.
    fn kind_of(code: &str) -> Kind {
        classify(code).kind(1.0)
    }

    #[test]
    fn long_format_codes_stay_linear() {
        // One copy of the rest of the code per letter would be quadratic and
        // not finish in test time.
        let code = "a".repeat(1_000_000);
        assert_eq!(kind_of(&code), Kind::Number);
    }

    #[test]
    fn builtin_ids() {
        assert_eq!(builtin(0).kind(1.0), Kind::Number);
        assert_eq!(builtin(2).kind(1.0), Kind::Number);
        assert_eq!(builtin(14).kind(1.0), Kind::Date);
        assert_eq!(builtin(20).kind(1.0), Kind::Time);
        assert_eq!(builtin(22).kind(1.0), Kind::DateTime);
        assert_eq!(builtin(46).kind(1.0), Kind::Duration);
        assert_eq!(builtin(49).kind(1.0), Kind::Number, "49 is text (@)");
        assert_eq!(builtin(71).kind(45_352.0), Kind::Date, "Thai date");
        assert_eq!(builtin(76).kind(0.5), Kind::Time, "Thai time");
        assert_eq!(builtin(77).kind(1.5), Kind::DateTime);
        assert_eq!(builtin(79).kind(1.5), Kind::Duration);
        assert_eq!(builtin(62).kind(1.5), Kind::Number, "Thai number");
    }

    #[test]
    fn padding_and_fill_arguments_do_not_open_a_quote() {
        let format = classify("0_\";yyyy-mm-dd");
        assert_eq!(format.kind(1.0), Kind::Number);
        assert_eq!(format.kind(-45_352.0), Kind::Date);
        assert_eq!(classify("0*\";hh:mm").kind(-0.5), Kind::Time);
    }

    #[test]
    fn the_value_picks_the_section() {
        let conditional = classify("[>=1]yyyy-mm-dd;0.00");
        assert_eq!(conditional.kind(0.5), Kind::Number);
        assert_eq!(conditional.kind(45_352.0), Kind::Date);
        let three = classify("[<1]hh:mm;[<100]0.0;yyyy-mm-dd");
        assert_eq!(three.kind(0.25), Kind::Time);
        assert_eq!(three.kind(50.0), Kind::Number);
        assert_eq!(three.kind(45_352.0), Kind::Date);
        // Without conditions: positive; negative; zero.
        let signs = classify("yyyy-mm-dd;0;\"none\"");
        assert_eq!(signs.kind(45_352.0), Kind::Date);
        assert_eq!(signs.kind(-3.0), Kind::Number);
        assert_eq!(signs.kind(0.0), Kind::Number);
        // Two sections: positive and zero; negative.
        let two = classify("hh:mm;0");
        assert_eq!(two.kind(0.0), Kind::Time);
        assert_eq!(two.kind(-1.0), Kind::Number);
        // A value no condition takes stays a number.
        assert_eq!(classify("[>=1]yyyy-mm-dd;[<0]0").kind(0.5), Kind::Number);
    }

    #[test]
    fn locale_dependent_builtins_follow_the_value() {
        for id in [34, 35, 55, 56] {
            assert_eq!(builtin(id).kind(0.5), Kind::Time, "{id}");
            assert_eq!(builtin(id).kind(45_352.0), Kind::Date, "{id}");
            assert_eq!(builtin(id).kind(45_352.5), Kind::Number, "{id}");
            assert_eq!(builtin(id).kind(0.0), Kind::Number, "{id}");
        }
    }

    #[test]
    fn custom_codes() {
        assert_eq!(kind_of("yyyy-mm-dd"), Kind::Date);
        assert_eq!(kind_of("mmm"), Kind::Date);
        assert_eq!(kind_of("dd/mm/yyyy hh:mm"), Kind::DateTime);
        assert_eq!(kind_of("hh:mm:ss"), Kind::Time);
        assert_eq!(kind_of("mm:ss"), Kind::Time, "m before s is minutes");
        assert_eq!(kind_of("mm/dd hh:mm"), Kind::DateTime);
        assert_eq!(kind_of("h:mm AM/PM"), Kind::Time);
        assert_eq!(kind_of("h:mm:ss AM/PM"), Kind::Time);
        assert_eq!(kind_of("[$-F400]h:mm:ss\\ AM/PM"), Kind::Time);
        assert_eq!(kind_of("AM/PM h:mm"), Kind::Time);
        assert_eq!(kind_of("h:mm a/p"), Kind::Time);
        assert_eq!(kind_of("[h]:mm:ss"), Kind::Duration);
        assert_eq!(kind_of("[$-409]d-mmm-yy;@"), Kind::Date);
        assert_eq!(kind_of("[Red]0.00"), Kind::Number);
        assert_eq!(kind_of("0.00E+00"), Kind::Number);
        assert_eq!(
            kind_of("#,##0.00 \"days\""),
            Kind::Number,
            "quoted text is literal"
        );
        assert_eq!(kind_of("0\\d"), Kind::Number, "escaped letter is literal");
        assert_eq!(kind_of("General"), Kind::Number);
        assert_eq!(
            kind_of("0;\"yyyy\";0"),
            Kind::Number,
            "a positive value uses the first section"
        );
    }
}
