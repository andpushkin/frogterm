//! Cal (cal-online.co.il) as a spending system: plain HTTPS + JSON, the
//! calls Cal's own web app makes (no browser):
//! 1. user name + password → a session token (no SMS code),
//! 2. the cards (and the day each is debited on),
//! 3. per card this month's and next month's billing cycles (each debit's
//!    total as Cal gives it, and its charges), and the charges not cleared yet.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::{Card, Charge, Cycle, Http, Login, Purchase, Statement};
use crate::date::Date;

pub const LOGIN_URL: &str = "https://api-cc.cal-online.co.il/Authentication/api/login/regularLogin";
pub const CARDS_URL: &str = "https://api.cal-online.co.il/Authentication/api/account/init";
pub const CYCLE_URL: &str = "https://api.cal-online.co.il/Transactions/api/transactionsDetails/getCardTransactionsDetails";
pub const PENDING_URL: &str = "https://api.cal-online.co.il/Transactions/api/approvals/getClearanceRequests";
/// Sent by Cal's web app with every call.
const SITE_ID: &str = "09031987-273E-2311-906C-8AF85B17C8D9";
const ORIGIN: &str = "https://digital-web.cal-online.co.il";
/// `trnTypeCode` of an installment payment ("תשלומים").
const INSTALLMENTS: &str = "8";

/// Logs in and reads every card's cycles of this and next month, and the
/// charges not cleared yet.
pub fn fetch(http: &mut dyn Http, login: &Login, today: Date) -> Result<Statement> {
    let body = json!({ "username": login.user, "password": login.password, "uuid": login.device_id, "newPassword": null });
    let r = call(http, "login", LOGIN_URL, None, &body)?;
    let token = r["result"]["calConnectToken"].as_str().filter(|t| !t.is_empty()).context("login: no session token")?;
    let auth = format!("CALAuthScheme {token}");

    let r = call(http, "cards", CARDS_URL, Some(&auth), &json!({}))?;
    let (cards, days): (Vec<String>, Vec<Card>) = r["result"]["cards"]
        .as_array()
        .context("cards: no list")?
        .iter()
        .filter_map(|c| {
            let day = c["currentDebitDay"].as_u64().and_then(|d| u8::try_from(d).ok()).filter(|d| (1..=31).contains(d));
            Some((c["cardUniqueId"].as_str()?.to_string(), Card { debit_day: day }))
        })
        .unzip();

    let next = Date::from_days(Date { day: 1, ..today }.days_since_epoch() + 31);
    let mut cycles = Vec::new();
    for (i, card) in cards.iter().enumerate() {
        for (month, year) in [(today.month, today.year), (next.month, next.year)] {
            let body = json!({ "cardUniqueId": card, "month": month.to_string(), "year": year.to_string() });
            cycles.extend(parse_cycles(i, &call(http, "transactions", CYCLE_URL, Some(&auth), &body)?));
        }
    }
    // the charges not cleared yet are only among the latest purchases: without them the sums still hold
    let pending = match call(http, "pending", PENDING_URL, Some(&auth), &json!({ "cardUniqueIDArray": cards })) {
        Ok(r) => parse_pending(&r),
        Err(e) => {
            log::warn!("cal: {e:#}");
            Vec::new()
        }
    };
    Ok(Statement { cards: days, cycles, pending })
}

/// POSTs `body`; the reply must be HTTP 2xx and JSON with `statusCode` 1
/// (96: nothing to show, also fine). An error says what Cal said (its
/// message, e.g. "try again later"), never the body sent (it holds the
/// password).
fn call(http: &mut dyn Http, what: &str, url: &str, auth: Option<&str>, body: &Value) -> Result<Value> {
    let mut headers = vec![("X-Site-Id", SITE_ID), ("Origin", ORIGIN)];
    if let Some(auth) = auth {
        headers.push(("Authorization", auth));
    }
    let (status, reply) = http.post_json(url, &headers, &body.to_string()).with_context(|| format!("{what}: request failed"))?;
    let v: Option<Value> = serde_json::from_slice(&reply).ok();
    let said = v.as_ref().map_or("", |v| v["title"].as_str().or(v["statusDescription"].as_str()).unwrap_or(""));
    let said: String = said.chars().take(200).collect();
    if !(200..300).contains(&status) {
        bail!("{what}: HTTP {status} {said}");
    }
    let v = v.with_context(|| format!("{what}: not JSON"))?;
    match v["statusCode"].as_i64() {
        Some(1 | 96) => Ok(v),
        code => bail!("{what}: status {code:?} {said}"),
    }
}

fn agorot(v: &Value) -> i64 {
    (v.as_f64().unwrap_or(0.0) * 100.0).round() as i64
}

/// `"2026-11-30T19:25:00"` → 30 Nov 2026, minute 1165.
fn when(v: &Value) -> Option<(Date, u16)> {
    let s = v.as_str()?;
    let date = Date { year: s.get(0..4)?.parse().ok()?, month: s.get(5..7)?.parse().ok()?, day: s.get(8..10)?.parse().ok()? };
    let hm = |a, b| s.get(a..b).and_then(|x| x.parse::<u16>().ok()).unwrap_or(0);
    Some((date, hm(11, 13) * 60 + hm(14, 16)))
}

fn merchant(t: &Value) -> String {
    t["merchantName"].as_str().unwrap_or("").trim().to_string()
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// The billing cycles of one card's month (`getCardTransactionsDetails`).
pub fn parse_cycles(card: usize, r: &Value) -> Vec<Cycle> {
    list(&r["result"]["bankAccounts"])
        .iter()
        .flat_map(|a| list(&a["debitDates"]))
        .filter_map(|d| {
            let charges = list(&d["transactions"])
                .iter()
                .filter_map(|t| {
                    let (date, minute) = when(&t["trnPurchaseDate"])?;
                    let payments = t["numOfPayments"].as_u64().unwrap_or(0) as u32;
                    let installments = payments > 0 || t["trnTypeCode"].as_str() == Some(INSTALLMENTS);
                    // what it cost: the shekels charged, or the full price of one in installments
                    let amount = agorot(&t["amtBeforeConvAndIndex"]);
                    let cost = if installments { agorot(&t["trnAmt"]) } else { amount };
                    Some(Charge {
                        purchase: Purchase { date, minute, amount: cost, merchant: merchant(t) },
                        amount,
                        payment: installments.then(|| (t["curPaymentNum"].as_u64().unwrap_or(1) as u32, payments)),
                    })
                })
                .collect();
            Some(Cycle { card, debit: when(&d["date"])?.0, total: shekel_total(&d["totalDebits"]), charges })
        })
        .collect()
}

/// A debit's `totalDebits` (one per currency): the shekels; Cal leaves the
/// amount out when there is nothing to pay.
fn shekel_total(totals: &Value) -> i64 {
    list(totals).iter().find(|t| t["currencySymbol"].as_str() == Some("₪")).map_or(0, |t| agorot(&t["amount"]))
}

/// Charges not cleared yet (`getClearanceRequests`), shekel ones only (one
/// in another currency has no shekel amount yet).
pub fn parse_pending(r: &Value) -> Vec<Purchase> {
    list(&r["result"]["cardsList"])
        .iter()
        .flat_map(|c| list(&c["authDetalisList"]))
        .filter(|t| t["trnCurrencySymbol"].as_str() == Some("₪"))
        .filter_map(|t| {
            let (date, minute) = when(&t["trnPurchaseDate"])?;
            Some(Purchase { date, minute, amount: agorot(&t["trnAmt"]), merchant: merchant(t) })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: Date = Date { year: 2026, month: 12, day: 1 };

    fn d(month: u8, day: u8) -> Date {
        Date { year: 2026, month, day }
    }

    fn tx(purchased: &str, amount: f64, price: f64, code: &str, payment: u64, payments: u64, merchant: &str) -> Value {
        json!({ "trnPurchaseDate": purchased, "amtBeforeConvAndIndex": amount, "trnAmt": price, "merchantName": merchant,
                "trnTypeCode": code, "curPaymentNum": payment, "numOfPayments": payments })
    }

    /// One debit of a month; `total` its ₪ amount as Cal gives it (`None`: left out, as Cal does for 0).
    fn month_with(debit: &str, total: Option<f64>, txs: Vec<Value>) -> Value {
        let mut shekels = json!({ "currencySymbol": "₪" });
        if let Some(t) = total {
            shekels["amount"] = json!(t);
        }
        json!({ "statusCode": 1, "result": { "bankAccounts": [ {
            "debitDates": [ { "date": debit, "totalDebits": [ { "currencySymbol": "$", "amount": 9.99 }, shekels ], "transactions": txs } ],
            "immidiateDebits": { "debitDays": [] } } ] } })
    }

    fn month(debit: &str, txs: Vec<Value>) -> Value {
        month_with(debit, None, txs)
    }

    #[test]
    fn a_debits_total_is_cals_shekel_total() {
        let c = parse_cycles(0, &month_with("2027-01-15T00:00:00", Some(3050.93), vec![]));
        assert_eq!((c[0].debit, c[0].total), (Date { year: 2027, month: 1, day: 15 }, 305_093));
        let c = parse_cycles(0, &month_with("2027-01-10T00:00:00", None, vec![tx("2026-12-13T09:16:00", 47.53, 47.53, "5", 0, 0, "x")]));
        assert_eq!(c[0].total, 0, "no amount: nothing to pay, whatever the charges");
    }

    #[test]
    fn a_month_parses_into_its_cycle_and_charges() {
        let r = month(
            "2026-12-10T00:00:00",
            vec![
                tx("2026-11-30T19:25:00", 28.8, 28.8, "5", 0, 0, " Shop "),
                tx("2026-11-20T10:00:00", 374.75, 1499.0, "8", 1, 4, "Phone"),
                tx("bad date", 1.0, 1.0, "5", 0, 0, "x"),
            ],
        );
        let c = parse_cycles(2, &r);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].card, c[0].debit), (2, d(12, 10)));
        let shop = Purchase { date: d(11, 30), minute: 19 * 60 + 25, amount: 2880, merchant: "Shop".into() };
        let phone = Purchase { date: d(11, 20), minute: 600, amount: 149_900, merchant: "Phone".into() };
        assert_eq!(
            c[0].charges,
            vec![Charge { purchase: shop, amount: 2880, payment: None }, Charge { purchase: phone, amount: 37_475, payment: Some((1, 4)) },]
        );
    }

    #[test]
    fn only_shekel_charges_not_cleared_yet_count() {
        let r = json!({ "statusCode": 1, "result": { "cardsList": [ { "authDetalisList": [
            { "trnPurchaseDate": "2026-12-01T15:54:22", "trnAmt": 100, "trnCurrencySymbol": "₪", "merchantName": "Bit" },
            { "trnPurchaseDate": "2026-12-01T09:00:00", "trnAmt": 20, "trnCurrencySymbol": "$", "merchantName": "Web" } ] } ] } });
        assert_eq!(parse_pending(&r), vec![Purchase { date: d(12, 1), minute: 15 * 60 + 54, amount: 10_000, merchant: "Bit".into() }]);
    }

    /// One call: URL, headers, body.
    type Asked = (String, Vec<(String, String)>, Value);

    /// Replies in call order (HTTP 200 unless `status` says otherwise);
    /// records what was asked.
    struct Fake {
        replies: Vec<Value>,
        asked: Vec<Asked>,
        status: u16,
    }

    impl Fake {
        fn new(replies: Vec<Value>) -> Fake {
            Fake { replies, asked: Vec::new(), status: 200 }
        }
    }

    impl Http for Fake {
        fn post_json(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> Result<(u16, Vec<u8>)> {
            let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            self.asked.push((url.to_string(), headers, serde_json::from_str(body).unwrap()));
            Ok((self.status, self.replies.remove(0).to_string().into_bytes()))
        }
    }

    const LOGIN: Login = Login { user: "me", password: "secret", device_id: "uuid-1" };

    #[test]
    fn fetch_logs_in_and_reads_both_months_of_every_card() {
        let mut http = Fake::new(vec![
            json!({ "statusCode": 1, "result": { "calConnectToken": "TOKEN" } }),
            json!({ "statusCode": 1, "result": { "cards": [ { "cardUniqueId": "A", "currentDebitDay": 10 } ] } }),
            month_with("2026-12-10T00:00:00", Some(28.8), vec![tx("2026-11-30T19:25:00", 28.8, 28.8, "5", 0, 0, "Shop")]),
            month("2027-01-10T00:00:00", vec![]),
            json!({ "statusCode": 96, "result": null }),
        ]);
        let st = fetch(&mut http, &LOGIN, TODAY).unwrap();
        assert_eq!((&st.cards[..], st.cycles.len(), st.pending.len()), (&[Card { debit_day: Some(10) }][..], 2, 0));
        assert_eq!(super::super::summarize(&st, TODAY).period, 2880);
        let urls: Vec<&str> = http.asked.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(urls, [LOGIN_URL, CARDS_URL, CYCLE_URL, CYCLE_URL, PENDING_URL]);
        let auth = |i: usize| http.asked[i].1.iter().find(|(k, _)| k == "Authorization").map(|(_, v)| v.clone());
        assert_eq!(auth(0), None);
        assert!((1..5).all(|i| auth(i).as_deref() == Some("CALAuthScheme TOKEN")));
        assert!(http.asked.iter().all(|a| a.1.contains(&("X-Site-Id".into(), SITE_ID.into()))));
        assert_eq!(http.asked[0].2["username"], "me");
        assert_eq!(http.asked[2].2, json!({ "cardUniqueId": "A", "month": "12", "year": "2026" }));
        assert_eq!(http.asked[3].2, json!({ "cardUniqueId": "A", "month": "1", "year": "2027" }));
    }

    #[test]
    fn a_failed_login_never_shows_the_password() {
        let mut http = Fake::new(vec![json!({ "statusCode": 2, "title": "bad" })]);
        let e = format!("{:#}", fetch(&mut http, &LOGIN, TODAY).unwrap_err());
        assert!(e.contains("login") && !e.contains("secret"), "{e}");
    }

    #[test]
    fn an_http_error_says_what_cal_said() {
        let said = "לא ניתן להשלים כרגע את הפעולה";
        let mut http = Fake::new(vec![json!({ "result": null, "statusDescription": said, "statusCode": -1 })]);
        http.status = 500;
        let e = format!("{:#}", fetch(&mut http, &LOGIN, TODAY).unwrap_err());
        assert!(e.contains("login") && e.contains("HTTP 500") && e.contains(said) && !e.contains("password?"), "{e}");
    }

    #[test]
    fn an_http_error_without_json_says_the_status() {
        let mut http = Fake::new(vec![json!("<html>")]);
        http.status = 503;
        let e = format!("{:#}", fetch(&mut http, &LOGIN, TODAY).unwrap_err());
        assert!(e.contains("login: HTTP 503"), "{e}");
    }
}
