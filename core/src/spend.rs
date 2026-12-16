//! Card spending, whatever system it comes from.
//!
//! A system (`System`: Cal, …) turns its own API into a `Statement`: the
//! billing cycles of its cards and the charges not cleared yet. Everything
//! after that is the same for every system: the sums (`summarize`), one
//! person's accounts of several systems together (`Spend::merge`), what is
//! stored and the box on the screen.
//!
//! To add a system: a module that fetches a `Statement` (like `cal`), a
//! `System` variant and its line in `System::ALL`, `name` and `fetch`.
//!
//! Amounts are in agorot (1/100 ₪).

use anyhow::Result;

use crate::date::Date;

pub mod cal;

/// Purchases kept in `Spend::last`.
pub const LAST: usize = 3;

/// One purchase: when, how much, where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Purchase {
    pub date: Date,
    /// Minutes after local midnight (orders one day's purchases).
    pub minute: u16,
    /// What it cost (a purchase in installments: its full price).
    pub amount: i64,
    pub merchant: String,
}

/// A purchase, or one installment payment of it, in a billing cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Charge {
    pub purchase: Purchase,
    /// What this cycle debits for it.
    pub amount: i64,
    /// Installments: (this payment, of how many); `None` for a plain purchase.
    pub payment: Option<(u32, u32)>,
}

/// One debit of one card and the charges in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cycle {
    /// Which card of the statement (0-based).
    pub card: usize,
    pub debit: Date,
    pub charges: Vec<Charge>,
}

/// What a system tells about one login's cards.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Statement {
    pub cards: usize,
    /// At least each card's next debit (later or earlier ones may come too).
    pub cycles: Vec<Cycle>,
    /// Charges not cleared yet (in shekels).
    pub pending: Vec<Purchase>,
}

/// What the screen shows of one person.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Spend {
    /// The next debit of every card, summed.
    pub period: i64,
    /// Installment payments in `period`.
    pub installments: i64,
    /// The newest purchases first, at most `LAST`: those not cleared yet too,
    /// one in installments once (with its first payment).
    pub last: Vec<Purchase>,
}

impl Spend {
    /// `period` without the installment payments.
    pub fn without_installments(&self) -> i64 {
        self.period - self.installments
    }

    /// Another account of the same person added in.
    pub fn merge(&mut self, other: Spend) {
        self.period += other.period;
        self.installments += other.installments;
        self.last.extend(other.last);
        newest_first(&mut self.last);
    }
}

/// One person (a column of the box): `None` = never fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub spend: Option<Spend>,
}

/// The logins' results (name, its spending or `None` if it failed) as one
/// account per name, in the order the names first come: a person's logins
/// added up; one of them failing fails the person (a part would mislead).
pub fn by_person(results: impl IntoIterator<Item = (String, Option<Spend>)>) -> Vec<Account> {
    let mut out: Vec<(Account, bool)> = Vec::new();
    for (name, spend) in results {
        let i = match out.iter().position(|(a, _)| a.name == name) {
            Some(i) => i,
            None => {
                out.push((Account { name, spend: None }, true));
                out.len() - 1
            }
        };
        let (account, ok) = &mut out[i];
        match spend {
            Some(s) if *ok => match &mut account.spend {
                Some(total) => total.merge(s),
                None => account.spend = Some(s),
            },
            _ => {
                *ok = false;
                account.spend = None;
            }
        }
    }
    out.into_iter().map(|(a, _)| a).collect()
}

fn newest_first(p: &mut Vec<Purchase>) {
    p.sort_by_key(|a| std::cmp::Reverse((a.date, a.minute)));
    p.truncate(LAST);
}

/// A card's debits this many days apart or closer are one debit: its debit
/// day was moved (the old debit's charges cancelled by a credit, and charged
/// again on the new day). Monthly debits are 28 days apart or more.
const MOVED_DEBIT_DAYS: i64 = 20;

/// The sums as of local date `today`: a card's period is its next debit on or
/// after today (with the debit after it, if its debit day was moved).
pub fn summarize(st: &Statement, today: Date) -> Spend {
    let mut s = Spend::default();
    for card in 0..st.cards {
        let ahead = || st.cycles.iter().filter(|c| c.card == card && c.debit >= today);
        let Some(next) = ahead().map(|c| c.debit.days_since_epoch()).min() else { continue };
        let period = ahead().filter(|c| c.debit.days_since_epoch() - next <= MOVED_DEBIT_DAYS);
        for ch in period.flat_map(|c| &c.charges) {
            s.period += ch.amount;
            if ch.payment.is_some() {
                s.installments += ch.amount;
            }
        }
    }
    let charged = st.cycles.iter().flat_map(|c| &c.charges).filter(|ch| matches!(ch.payment, None | Some((1, _))));
    s.last = charged.map(|ch| ch.purchase.clone()).chain(st.pending.iter().cloned()).collect();
    newest_first(&mut s.last);
    s
}

/// One HTTPS POST of a JSON body (`Content-Type: application/json`) with
/// these extra `headers`. Returns the response body.
pub trait Http {
    fn post_json(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Vec<u8>>;
}

/// A login of one system.
#[derive(Debug, Clone, Copy)]
pub struct Login<'a> {
    pub user: &'a str,
    pub password: &'a str,
    /// A random UUID, for systems whose login wants a device id.
    pub device_id: &'a str,
}

/// The systems spending comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum System {
    /// Cal (cal-online.co.il): user name and password of its website.
    Cal,
}

impl System {
    pub const ALL: [System; 1] = [System::Cal];

    /// Its name in the settings, e.g. `spend1_system = "cal"`.
    pub fn name(self) -> &'static str {
        match self {
            System::Cal => "cal",
        }
    }

    pub fn parse(name: &str) -> Option<System> {
        System::ALL.into_iter().find(|s| s.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Logs in and reads the login's cards, as of local date `today`.
    pub fn fetch(self, http: &mut dyn Http, login: &Login, today: Date) -> Result<Statement> {
        match self {
            System::Cal => cal::fetch(http, login, today),
        }
    }
}

/// `1234567` → `"₪12,346"` (whole shekels, thousands separated).
pub fn shekels(agorot: i64) -> String {
    let n = (agorot as f64 / 100.0).round() as i64;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{}₪{out}", if n < 0 { "-" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: Date = Date { year: 2026, month: 12, day: 1 };

    fn d(year: i32, month: u8, day: u8) -> Date {
        Date { year, month, day }
    }

    fn buy(date: Date, minute: u16, amount: i64, merchant: &str) -> Purchase {
        Purchase { date, minute, amount, merchant: merchant.into() }
    }

    fn plain(p: Purchase) -> Charge {
        Charge { amount: p.amount, purchase: p, payment: None }
    }

    fn installment(p: Purchase, amount: i64, n: u32, of: u32) -> Charge {
        Charge { purchase: p, amount, payment: Some((n, of)) }
    }

    fn statement() -> Statement {
        let phone = buy(d(2026, 11, 30), 600, 100_000, "Phone");
        let sofa = buy(d(2026, 9, 16), 700, 179_630, "Sofa");
        Statement {
            cards: 3,
            cycles: vec![
                // card 0: debit tomorrow; the January cycle is not yet the period
                Cycle {
                    card: 0,
                    debit: d(2026, 12, 2),
                    charges: vec![plain(buy(d(2026, 11, 5), 0, 50_000, "A")), plain(buy(d(2026, 11, 7), 0, 10_360, "B"))],
                },
                Cycle { card: 0, debit: d(2027, 1, 2), charges: vec![] },
                // card 1: plain purchases and installments; the next payments in January
                Cycle {
                    card: 1,
                    debit: d(2026, 12, 10),
                    charges: vec![
                        plain(buy(d(2026, 11, 28), 900, 28_320, "C")),
                        plain(buy(d(2026, 11, 29), 500, 1_030, "D")),
                        plain(buy(d(2026, 11, 30), 1165, 2_880, "E")),
                        installment(phone.clone(), 25_000, 1, 4),
                        installment(sofa.clone(), 22_454, 3, 8),
                    ],
                },
                Cycle { card: 1, debit: d(2027, 1, 10), charges: vec![installment(phone, 25_000, 2, 4), installment(sofa, 22_454, 4, 8)] },
                // card 2: nothing
                Cycle { card: 2, debit: d(2026, 12, 10), charges: vec![] },
            ],
            pending: vec![buy(d(2026, 12, 1), 954, 10_000, "Pending")],
        }
    }

    #[test]
    fn the_period_is_every_cards_next_debit_and_installments_are_split_out() {
        let s = summarize(&statement(), TODAY);
        assert_eq!(s.period, 60_360 + 28_320 + 1_030 + 2_880 + 25_000 + 22_454);
        assert_eq!(s.installments, 25_000 + 22_454);
        assert_eq!(s.without_installments(), 60_360 + 28_320 + 1_030 + 2_880);
    }

    #[test]
    fn after_its_debit_day_a_card_counts_its_next_cycle() {
        let s = summarize(&statement(), d(2026, 12, 3));
        // card 0: January (empty); card 1: still 10 Dec
        assert_eq!(s.period, 28_320 + 1_030 + 2_880 + 25_000 + 22_454);
    }

    #[test]
    fn a_moved_debit_day_counts_both_debits_of_the_card() {
        // Cal moved the debit from the 10th to the 15th: the 10 Jan cycle keeps
        // its charges and a credit cancelling them, which come again as one
        // charge on 15 Jan ("charges moved: the debit date changed")
        let moved = buy(d(2026, 12, 15), 0, 300_000, "Moved");
        let st = Statement {
            cards: 1,
            cycles: vec![
                Cycle { card: 0, debit: d(2026, 12, 10), charges: vec![plain(buy(d(2026, 12, 1), 0, 99_999, "Paid"))] },
                Cycle {
                    card: 0,
                    debit: d(2027, 1, 10),
                    charges: vec![
                        plain(buy(d(2026, 12, 12), 0, 170_000, "Shop")),
                        installment(buy(d(2026, 10, 1), 0, 520_000, "Car"), 130_000, 2, 4),
                        plain(Purchase { amount: -300_000, ..moved.clone() }),
                    ],
                },
                Cycle { card: 0, debit: d(2027, 1, 15), charges: vec![plain(moved)] },
            ],
            pending: vec![],
        };
        let s = summarize(&st, d(2026, 12, 16));
        assert_eq!((s.period, s.installments), (300_000, 130_000));
    }

    #[test]
    fn the_last_purchases_are_the_newest_once_each_installments_at_full_price() {
        let s = summarize(&statement(), TODAY);
        let last: Vec<(&str, i64)> = s.last.iter().map(|p| (p.merchant.as_str(), p.amount)).collect();
        // the phone's second payment (January) is not a second purchase
        assert_eq!(last, [("Pending", 10_000), ("E", 2_880), ("Phone", 100_000)]);
    }

    #[test]
    fn one_persons_accounts_add_up_and_keep_the_newest_purchases() {
        let mut a = summarize(&statement(), TODAY);
        let b = Spend { period: 500, installments: 100, last: vec![buy(d(2026, 11, 30), 1200, 7, "Other system")] };
        a.merge(b);
        assert_eq!((a.period, a.installments), (60_360 + 28_320 + 1_030 + 2_880 + 25_000 + 22_454 + 500, 25_000 + 22_454 + 100));
        let last: Vec<&str> = a.last.iter().map(|p| p.merchant.as_str()).collect();
        assert_eq!(last, ["Pending", "Other system", "E"]);
    }

    #[test]
    fn logins_of_one_name_make_one_person_and_a_failed_one_fails_it() {
        let s = |period| Some(Spend { period, ..Spend::default() });
        let people = by_person([("A".into(), s(1)), ("B".into(), s(10)), ("A".into(), s(2)), ("C".into(), s(5)), ("C".into(), None)]);
        let got: Vec<(&str, Option<i64>)> = people.iter().map(|a| (a.name.as_str(), a.spend.as_ref().map(|s| s.period))).collect();
        assert_eq!(got, [("A", Some(3)), ("B", Some(10)), ("C", None)]);
        let failed_first = by_person([("A".into(), None), ("A".into(), s(2))]);
        assert_eq!(failed_first[0].spend, None);
    }

    #[test]
    fn systems_are_named_in_the_settings() {
        assert_eq!(System::parse("cal"), Some(System::Cal));
        assert_eq!(System::parse(" CAL "), Some(System::Cal));
        assert_eq!(System::parse("max"), None);
        assert!(System::ALL.iter().all(|&s| System::parse(s.name()) == Some(s)));
    }

    #[test]
    fn amounts_show_in_whole_shekels_with_thousands() {
        assert_eq!(shekels(1_234_567), "₪12,346");
        assert_eq!(shekels(16_789), "₪168");
        assert_eq!(shekels(0), "₪0");
        assert_eq!(shekels(123_456_789), "₪1,234,568");
        assert_eq!(shekels(-5_000), "-₪50");
    }
}
