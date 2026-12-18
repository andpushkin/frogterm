//! The boxes drawn over the photo, in a row along the bottom edge: today's
//! events (left), the card spending of each person (middle, when logins are
//! set) and the weather (right); together they cover < 20 % of the screen
//! (owner's limit).
//!
//! ```text
//! ┌──────────────────────┐ ┌────────────┐ ┌────────────┐ ┌────────────┐
//! │Wed 25 Nov 06:00 ▲06:21│ │Dana ₪12,346│ │Avi   ₪2,310│ │ 06  08  12 │
//! │08:00  Иврит (שפה)     │ │w/o i ₪11,111│ │w/o i  ₪2,310│ │ ☼   ☁   ☂  │
//! │08:45  Математика      │ │₪100 Bit     │ │ ₪45 Super  │ │ 14° 18° 17°│
//! │13:00  Акробатика +5   │ │ ₪29 Pharm   │ │₪120 Fuel   │ │ 0% 10% 70% │
//! └──────────────────────┘ └────────────┘ └────────────┘ └────────────┘
//! ```

use embedded_graphics::draw_target::Clipped;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::{Arc, Circle, Line, PrimitiveStyle, PrimitiveStyleBuilder, Rectangle, StrokeAlignment, Triangle};
use u8g2_fonts::fonts;
use u8g2_fonts::types::{FontColor, HorizontalAlignment, VerticalPosition};
use u8g2_fonts::FontRenderer;

use crate::calendar::DayEvent;
use crate::date::Date;
use crate::framebuf::{FrameBuffer, Ink, HEIGHT, WIDTH};
use crate::spend::{shekels, Spend};
use crate::text::{draw_mixed, draw_with_latin, is_rtl, width_with_latin, ASCENT, LRM, RLM};
use crate::weather::{HourSlot, Icon};

/// Icons are drawn inside an `ICON_SIZE`×`ICON_SIZE` square.
pub const ICON_SIZE: u32 = 28;
/// Event lines under the header; with more events the last line says "+N more".
pub const EVENT_ROWS: usize = 4;

/// The boxes along the bottom edge, left to right: events, a spending box
/// per person (at most `SPEND_BOXES`), weather.
pub const EVENTS_W: u32 = 226;
pub const SPEND_W: u32 = 199;
pub const WEATHER_W: u32 = 166;
pub const SPEND_BOXES: usize = 2;
pub const BOX_H: u32 = 93;
/// Between two boxes.
const BOX_GAP: u32 = 2;
/// The corner labels' distance from the screen's edges.
const MARGIN: u32 = 8;
/// The boxes' distance from the screen's bottom and sides.
const BOX_MARGIN: u32 = 2;
const PAD: i32 = 5;

/// How a box sits on the photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backdrop {
    /// White box (the photo under it is hidden).
    Solid,
    /// No fill: the photo shows through (pre-lightened with `dither::veil`);
    /// text gets a white outline so it stays readable.
    Clear,
}

pub struct EventsInfo<'a> {
    /// e.g. "Wed 25".
    pub date: &'a str,
    /// Right side of the header when there are no sun times: the place,
    /// e.g. "Tel Aviv" (empty: nothing).
    pub status: &'a str,
    /// Sunrise and sunset (local), the right side of the header.
    pub sun: Option<SunTimes>,
    /// `None` = calendar could not be fetched; empty = nothing (left) today.
    pub events: Option<&'a [&'a DayEvent]>,
    /// `events` are tomorrow's: the header says "Tomorrow" instead of the date.
    pub tomorrow: bool,
}

// all text is 14 px (owner's choice): bold only for the headings ("Tomorrow",
// the names), regular for everything else
static TITLE_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvB14_tf>();
/// The rows' times and labels: like the titles, not bold.
static ROW_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvR14_tf>();
static SMALL_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvR14_tf>();
static TEMP_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvR14_tf>();
/// The room's temperature and humidity in the weather tab: bigger than the
/// rest; the humidity bold for a damp or dry room.
static ROOM_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvR18_tf>();
static ROOM_BOLD_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvB18_tf>();
/// The days left inside the battery icon.
static BATTERY_FONT: FontRenderer = FontRenderer::new::<fonts::u8g2_font_helvB10_tf>();

// weather box rows (tops, relative to the box)
/// The three columns (`weather::OFFSETS`): the first one's middle, then the
/// same step between all of them (the icons evenly apart).
const FIRST_CX: i32 = 29;
const COL_STEP: i32 = 54;
const HOUR_Y: i32 = 3;
const ICON_CY: i32 = 33;
const TEMP_Y: i32 = 49;
const RAIN_Y: i32 = 72;
// events box rows
/// The baseline of the header's texts (date, names, amounts, sun times).
const HEADER_BASE: i32 = 16;
const RULE_Y: i32 = 19;
/// The rows' baselines: the first one, then `ROW_H` apart. Their text is
/// big (capitals 14 px) and set close: from `TEXT_TOP` above the baseline,
/// `TEXT_H` tall (to below the descenders).
const ROW_BASE: i32 = 35;
const ROW_H: i32 = 17;
const TEXT_TOP: i32 = 15;
const TEXT_H: i32 = 20;
/// The events box's left side (date, times, messages) and right side of the
/// titles: close to the border.
const EVENTS_PAD: i32 = 3;
/// Between a time's start, "-" and end (ink to ink).
const TIME_DASH_GAP: i32 = 1;
/// Between the time column (its widest ink) and the titles.
const TIME_TITLE_GAP: i32 = 4;

/// From this UV index on (WHO: "high") the UV is shown when it does not rain.
pub const UV_HIGH: f32 = 6.0;

/// Bottom row of a weather column: the rain chance if above 0 %, else a high
/// UV index, else nothing.
pub fn rain_or_uv(slot: &HourSlot) -> Option<(String, Ink)> {
    if slot.precip_pct > 0 {
        Some((format!("{}%", slot.precip_pct), Ink::Blue))
    } else if slot.uv >= UV_HIGH {
        Some((format!("UV {}", slot.uv.round() as i32), Ink::Red))
    } else {
        None
    }
}

/// Weather column heading, e.g. "14:00".
pub fn hour_label(hour: u8) -> String {
    format!("{hour:02}:00")
}

/// What the weather tab shows: the room's temperature and humidity, then
/// the hour 4 h ahead's unusual values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    /// The room's temperature in whole °C and relative humidity in %, big,
    /// e.g. "22° 74%" (no icon); the humidity bold and coloured when damp or
    /// dry (`room_watch::NORMAL_RH_PCT`).
    Room(i32, u8),
    /// Relative humidity, e.g. "61%" (droplet icon).
    Humidity(String),
    /// Wind speed, e.g. "11 km/h" (wind icon).
    Wind(String),
}

/// From this wind speed on (Beaufort 5, "fresh breeze") the wind is shown.
pub const WIND_STRONG_KMH: f32 = 30.0;
/// Normal humidity (owner): values outside it are shown.
pub const HUMIDITY_NORMAL_PCT: std::ops::RangeInclusive<u8> = 50..=75;

/// The tab's values: the room's temperature and humidity (`room`, from the
/// device's sensor) whenever known, first; of the hour ahead (`slot`) only
/// those out of the ordinary: low or high humidity, strong wind (no
/// precipitation: the box's columns show it already). The outdoor values
/// alone stay as wide as the weather box at most: when both do not fit,
/// the humidity is left out.
pub fn details(slot: Option<&HourSlot>, room: Option<(f32, f32)>) -> Vec<Detail> {
    let humidity =
        slot.and_then(|s| s.humidity_pct).filter(|h| !HUMIDITY_NORMAL_PCT.contains(h)).map(|h| Detail::Humidity(format!("{h}%")));
    let wind = slot.and_then(|s| s.wind_kmh).filter(|&w| w >= WIND_STRONG_KMH).map(|w| Detail::Wind(format!("{} km/h", w.round() as i32)));
    let mut outdoor: Vec<Detail> = humidity.into_iter().chain(wind).collect();
    if tab_width(&outdoor) > WEATHER_W as i32 {
        outdoor.retain(|d| !matches!(d, Detail::Humidity(_)));
    }
    let room = room.map(|(c, rh)| Detail::Room(c.round() as i32, rh.round().clamp(0.0, 100.0) as u8));
    room.into_iter().chain(outdoor).collect()
}

/// Event time column: "13:00-14:00", "22:00-..." (ends after today) or "all day".
pub fn event_time_label(e: &DayEvent) -> String {
    match (e.start, e.end) {
        (None, _) => "all day".to_string(),
        (Some((h, m)), Some((eh, em))) => format!("{h:02}:{m:02}-{eh:02}:{em:02}"),
        (Some((h, m)), None) => format!("{h:02}:{m:02}-..."),
    }
}

/// The pieces of a time label and where each starts (from the label's x):
/// "13:00", "-", "14:00" set `TIME_DASH_GAP` apart by their ink, closer
/// than the font sets them; "all day" as is.
fn time_pieces(label: &str) -> Vec<(&str, i32)> {
    let Some((from, to)) = label.split_once('-') else { return vec![(label, 0)] };
    let mut pieces = vec![(from, 0)];
    for piece in ["-", to] {
        let (prev, x) = *pieces.last().expect("not empty");
        let next = x + ink_span(prev).1 + TIME_DASH_GAP - ink_span(piece).0;
        pieces.push((piece, next));
    }
    pieces
}

/// Where the time label's ink ends (from the label's x).
fn time_width(label: &str) -> i32 {
    time_pieces(label).last().map_or(0, |&(s, x)| x + ink_span(s).1)
}

/// Columns of the ink of `s` in `ROW_FONT`: first, and one past the last.
fn ink_span(s: &str) -> (i32, i32) {
    ROW_FONT
        .get_rendered_dimensions(s, Point::zero(), VerticalPosition::Baseline)
        .ok()
        .and_then(|d| d.bounding_box)
        .map_or((0, 0), |b| (b.top_left.x, b.top_left.x + b.size.width as i32))
}

/// `title` in at most `lines` rows `width` wide: the words that fit in the
/// first, the rest in the second (too long for it: clipped when drawn); a
/// word too long for a row is cut where the row ends.
fn wrap_title(title: &str, width: i32, lines: usize) -> Vec<String> {
    let title = title.trim();
    if lines < 2 || row_width(title) <= width {
        return vec![title.to_string()];
    }
    let fits = |s: &str| row_width(s) <= width;
    // the longest run of whole words that fits; none: as many letters as fit
    let mut cut = title.char_indices().filter(|&(_, c)| c == ' ').map(|(i, _)| i).take_while(|&i| fits(&title[..i])).last();
    if cut.is_none() {
        cut = title.char_indices().map(|(i, _)| i).skip(1).take_while(|&i| fits(&title[..i])).last();
    }
    let Some(cut) = cut else { return vec![title.to_string()] };
    // the second row reads in the title's direction, whatever letter it starts with
    let rest = title[cut..].trim_start();
    let mark = if is_rtl(title) { RLM } else { LRM };
    let rest = if is_rtl(rest) == is_rtl(title) { rest.to_string() } else { format!("{mark}{rest}") };
    vec![title[..cut].trim_end().to_string(), rest]
}

/// The events' titles: x in the box and width. They start just after the
/// widest possible time label.
fn title_column() -> (i32, i32) {
    let x = EVENTS_PAD + time_width("00:00-00:00") + TIME_TITLE_GAP;
    (x, EVENTS_W as i32 - x - EVENTS_PAD)
}

/// Bottom-left box.
pub fn events_rect() -> Rectangle {
    Rectangle::new(Point::new(BOX_MARGIN as i32, (HEIGHT - BOX_MARGIN - BOX_H) as i32), Size::new(EVENTS_W, BOX_H))
}

/// Spending box `i` of `n` (`n` up to `SPEND_BOXES`): side by side, centred
/// between the events and the weather.
pub fn spend_rect(i: usize, n: usize) -> Rectangle {
    let e = events_rect();
    let from = e.top_left.x + (EVENTS_W + BOX_GAP) as i32;
    let room = weather_rect().top_left.x - BOX_GAP as i32 - from;
    let all = n as i32 * (SPEND_W + BOX_GAP) as i32 - BOX_GAP as i32;
    let x = from + (room - all) / 2 + i as i32 * (SPEND_W + BOX_GAP) as i32;
    Rectangle::new(Point::new(x, e.top_left.y), Size::new(SPEND_W, BOX_H))
}

/// Bottom-right box.
pub fn weather_rect() -> Rectangle {
    Rectangle::new(Point::new((WIDTH - BOX_MARGIN - WEATHER_W) as i32, (HEIGHT - BOX_MARGIN - BOX_H) as i32), Size::new(WEATHER_W, BOX_H))
}

/// The box outline (and white fill for `Solid`); everything drawn through the
/// returned target is clipped to the box, so text can never spill onto the photo.
fn frame<'a>(fb: &'a mut FrameBuffer, r: &Rectangle, backdrop: Backdrop) -> embedded_graphics::draw_target::Clipped<'a, FrameBuffer> {
    let mut t = fb.clipped(r);
    let style = match backdrop {
        Backdrop::Solid => PrimitiveStyleBuilder::new()
            .fill_color(Ink::White)
            .stroke_color(Ink::Black)
            .stroke_width(2)
            .stroke_alignment(StrokeAlignment::Inside)
            .build(),
        Backdrop::Clear => {
            PrimitiveStyleBuilder::new().stroke_color(Ink::Black).stroke_width(1).stroke_alignment(StrokeAlignment::Inside).build()
        }
    };
    let _ = r.into_styled(style).draw(&mut t);
    t
}

/// Draws labels; on a `Clear` backdrop every label first gets a 1 px white
/// outline so it reads on any photo.
#[derive(Clone, Copy)]
struct Pen {
    halo: bool,
}

const OUTLINE: [(i32, i32); 8] = [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)];

impl Pen {
    fn new(backdrop: Backdrop) -> Pen {
        Pen { halo: backdrop == Backdrop::Clear }
    }

    fn text<D: DrawTarget<Color = Ink>>(self, t: &mut D, font: &FontRenderer, s: &str, pos: Point, align: HorizontalAlignment, ink: Ink) {
        // a missing glyph or draw error only loses a label, never the whole screen
        if self.halo {
            for (dx, dy) in OUTLINE {
                let at = pos + Point::new(dx, dy);
                let _ = font.render_aligned(s, at, VerticalPosition::Top, align, FontColor::Transparent(Ink::White), t);
            }
        }
        let _ = font.render_aligned(s, pos, VerticalPosition::Top, align, FontColor::Transparent(ink), t);
    }

    /// `text` with `pos` on the text's baseline (lines up fonts of different sizes).
    fn text_on<D: DrawTarget<Color = Ink>>(
        self,
        t: &mut D,
        font: &FontRenderer,
        s: &str,
        pos: Point,
        align: HorizontalAlignment,
        ink: Ink,
    ) {
        if self.halo {
            for (dx, dy) in OUTLINE {
                let at = pos + Point::new(dx, dy);
                let _ = font.render_aligned(s, at, VerticalPosition::Baseline, align, FontColor::Transparent(Ink::White), t);
            }
        }
        let _ = font.render_aligned(s, pos, VerticalPosition::Baseline, align, FontColor::Transparent(ink), t);
    }

    /// Row text (event titles, amounts, merchants, the place), not bold:
    /// Latin in `ROW_FONT` like the labels, Cyrillic, Hebrew and ₪ in the
    /// events' font; `pos` on the baseline.
    fn row<D: DrawTarget<Color = Ink>>(self, t: &mut D, s: &str, pos: Point, ink: Ink) {
        let draw = |t: &mut D, at: Point, ink: Ink| {
            draw_with_latin(t, s, at, ink, &mut |t, piece, p| {
                let _ = ROW_FONT.render_aligned(
                    piece,
                    p,
                    VerticalPosition::Baseline,
                    HorizontalAlignment::Left,
                    FontColor::Transparent(ink),
                    t,
                );
                text_width(&ROW_FONT, piece)
            })
        };
        if self.halo {
            for (dx, dy) in OUTLINE {
                draw(t, pos + Point::new(dx, dy), Ink::White);
            }
        }
        draw(t, pos, ink);
    }

    /// `mixed` with `pos` on the text's baseline.
    fn mixed_on<D: DrawTarget<Color = Ink>>(self, t: &mut D, s: &str, pos: Point, ink: Ink) {
        self.mixed(t, s, pos - Point::new(0, ASCENT), ink);
    }

    fn mixed<D: DrawTarget<Color = Ink>>(self, t: &mut D, s: &str, pos: Point, ink: Ink) {
        if self.halo {
            for (dx, dy) in OUTLINE {
                draw_mixed(t, s, pos + Point::new(dx, dy), Ink::White);
            }
        }
        draw_mixed(t, s, pos, ink);
    }
}

/// `None` = weather could not be fetched.
/// Between sunrise and sunset in the events header.
const SUN_GAP: i32 = 4;

/// The weather columns: now, headed by the time it is drawn (`time`), with
/// its temperature (`outdoor` when measured, else the hour's forecast), +2 h,
/// +6 h.
pub fn draw_weather_box<'s>(
    fb: &mut FrameBuffer,
    forecast: Option<impl Iterator<Item = &'s HourSlot>>,
    outdoor: Option<f32>,
    time: Option<(u8, u8)>,
    backdrop: Backdrop,
) {
    let pen = Pen::new(backdrop);
    let r = weather_rect();
    let o = r.top_left;
    let mut t = frame(fb, &r, backdrop);
    let Some(slots) = forecast else {
        let mid = o + Point::new((r.size.width / 2) as i32, 40);
        pen.text(&mut t, &TITLE_FONT, "no weather", mid, HorizontalAlignment::Center, Ink::Black);
        return;
    };
    for (i, s) in slots.enumerate() {
        let cx = o.x + FIRST_CX + COL_STEP * i as i32;
        let at = |y: i32| Point::new(cx, o.y + y);
        let c = HorizontalAlignment::Center;
        let degrees = |t: f32| t.round() as i32;
        let now = match time {
            Some((h, m)) => format!("{h:02}:{m:02}"),
            None => hour_label(s.hour),
        };
        let (label, temp) = match i {
            0 => (now, format!("{}°", degrees(outdoor.unwrap_or(s.temp_c)))),
            _ => (hour_label(s.hour), format!("{}°", degrees(s.temp_c))),
        };
        pen.text(&mut t, &SMALL_FONT, &label, at(HOUR_Y), c, Ink::Black);
        draw_icon(&mut t, s.icon, at(ICON_CY), (!s.is_day).then_some(s.moon));
        pen.text(&mut t, &TEMP_FONT, &temp, at(TEMP_Y), c, Ink::Black);
        if let Some((label, ink)) = rain_or_uv(s) {
            pen.text(&mut t, &SMALL_FONT, &label, at(RAIN_Y), c, ink);
        }
    }
}

pub fn draw_events_box(fb: &mut FrameBuffer, info: &EventsInfo, backdrop: Backdrop) {
    let pen = Pen::new(backdrop);
    let r = events_rect();
    let o = r.top_left;
    let mut t = frame(fb, &r, backdrop);
    let at = |x: i32, y: i32| o + Point::new(x, y);
    let (day, day_ink) = if info.tomorrow { ("Tomorrow", Ink::Blue) } else { (info.date, Ink::Black) };
    pen.text_on(&mut t, &TITLE_FONT, day, at(EVENTS_PAD, HEADER_BASE), HorizontalAlignment::Left, day_ink);
    // right side, drawn right to left: sunrise and sunset, or the place
    // (which may be Cyrillic or Hebrew) when they are not known
    let mut right = r.size.width as i32 - PAD;
    match info.sun {
        Some((rise, set)) => {
            for (time, up) in [(set, false), (rise, true)] {
                let label = format!("{:02}:{:02}", time.0, time.1);
                pen.text_on(&mut t, &SMALL_FONT, &label, at(right, HEADER_BASE), HorizontalAlignment::Right, Ink::Black);
                right -= text_width(&SMALL_FONT, &label) + 1;
                // the glyph's horizon on the baseline
                sun_glyph(&mut t, at(right - 11, HEADER_BASE - 9), up, pen.halo);
                right -= 11 + SUN_GAP;
            }
        }
        None => pen.row(&mut t, info.status, at(right - row_width(info.status), HEADER_BASE), Ink::Black),
    }
    let _ = Line::new(at(PAD, RULE_Y), at(r.size.width as i32 - PAD, RULE_Y))
        .into_styled(PrimitiveStyle::with_stroke(Ink::Black, 1))
        .draw(&mut t);

    let events = match info.events {
        None => {
            pen.text_on(&mut t, &TITLE_FONT, "calendar unavailable", at(EVENTS_PAD, ROW_BASE + 8), HorizontalAlignment::Left, Ink::Black);
            return;
        }
        Some([]) => {
            pen.text_on(&mut t, &TITLE_FONT, "No more events today", at(EVENTS_PAD, ROW_BASE + 8), HorizontalAlignment::Left, Ink::Black);
            return;
        }
        Some(e) => e,
    };
    let (title_x, title_w) = title_column();
    let shown = if events.len() > EVENT_ROWS { EVENT_ROWS - 1 } else { events.len() };
    // rows left over (no "more" line) let long titles take a second row, first come first served
    let mut spare = EVENT_ROWS - shown - usize::from(shown < events.len());
    let mut row: i32 = 0;
    for e in events.iter().take(shown) {
        let base = ROW_BASE + ROW_H * row;
        let time = event_time_label(e);
        let ink = if e.start.is_some() { Ink::Black } else { Ink::Red };
        for (piece, x) in time_pieces(&time) {
            pen.text_on(&mut t, &ROW_FONT, piece, at(EVENTS_PAD + x, base), HorizontalAlignment::Left, ink);
        }
        let lines = wrap_title(&e.title, title_w, 1 + spare);
        spare -= lines.len() - 1;
        for line in lines {
            let base = ROW_BASE + ROW_H * row;
            // titles are clipped at the box edge
            let clip = Rectangle::new(at(title_x, base - TEXT_TOP), Size::new(title_w as u32, TEXT_H as u32));
            pen.row(&mut t.clipped(&clip), &line, at(title_x, base), Ink::Black);
            row += 1;
        }
    }
    if shown < events.len() {
        let base = ROW_BASE + ROW_H * row;
        let more = format!("+{} more", events.len() - shown);
        pen.text_on(&mut t, &ROW_FONT, &more, at(title_x, base), HorizontalAlignment::Left, Ink::Blue);
    }
}

// weather tab: a white box on the weather box's top edge: as wide as the
// box with the room in it, else sized to its values at the box's right end
const TAB_H: u32 = 20;
/// The tab's height with the room's big digits in it (one row).
const ROOM_TAB_H: u32 = 27;
/// The second row (the outdoor values under the room's digits): its height.
const TAB_ROW2_H: u32 = 17;
/// The digits' baseline above the bottom of a tab with the room.
const ROOM_BASE: i32 = 5;
/// Rows the tab shares with the weather box's top border.
const TAB_OVERLAP: i32 = 2;
const TAB_PAD: i32 = 5;
const DROP_W: i32 = 9;
const WIND_W: i32 = 14;
const ICON_GAP: i32 = 2;
const DETAIL_GAP: i32 = 8;
/// Between the room's temperature and its humidity.
const ROOM_GAP: i32 = 6;

/// How a text is coloured: one ink, or orange, which the panel lacks: a
/// red and yellow checker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paint {
    Ink(Ink),
    Orange,
}

/// Draws every pixel red or yellow by its place, a checker (orange).
struct Checker<'a, D>(&'a mut D);

impl<D: DrawTarget<Color = Ink>> Dimensions for Checker<'_, D> {
    fn bounding_box(&self) -> Rectangle {
        self.0.bounding_box()
    }
}

impl<D: DrawTarget<Color = Ink>> DrawTarget for Checker<'_, D> {
    type Color = Ink;
    type Error = D::Error;

    fn draw_iter<I: IntoIterator<Item = Pixel<Ink>>>(&mut self, pixels: I) -> Result<(), D::Error> {
        let ink = |p: Point| if (p.x + p.y) % 2 == 0 { Ink::Red } else { Ink::Yellow };
        self.0.draw_iter(pixels.into_iter().map(|Pixel(p, _)| Pixel(p, ink(p))))
    }
}

/// A detail's icon width (0: none) and texts, each with its font and paint.
fn detail_parts(d: &Detail) -> (i32, Vec<(String, &'static FontRenderer, Paint)>) {
    match d {
        Detail::Humidity(s) => (DROP_W, vec![(s.clone(), &SMALL_FONT, Paint::Ink(Ink::Black))]),
        Detail::Wind(s) => (WIND_W, vec![(s.clone(), &SMALL_FONT, Paint::Ink(Ink::Black))]),
        Detail::Room(c, rh) => {
            // damp bold red (the panel has no purple), dry bold orange
            let (font, paint) = match crate::room_watch::band(*rh) {
                1 => (&ROOM_BOLD_FONT, Paint::Ink(Ink::Red)),
                -1 => (&ROOM_BOLD_FONT, Paint::Orange),
                _ => (&ROOM_FONT, Paint::Ink(Ink::Black)),
            };
            (0, vec![(format!("{c}°"), &ROOM_FONT, Paint::Ink(Ink::Black)), (format!("{rh}%"), font, paint)])
        }
    }
}

/// A detail's width: its icon and texts.
fn detail_width(d: &Detail) -> i32 {
    let (icon, texts) = detail_parts(d);
    let icon = if icon > 0 { icon + ICON_GAP } else { 0 };
    icon + texts.iter().map(|(s, f, _)| text_width(f, s)).sum::<i32>() + ROOM_GAP * (texts.len() as i32 - 1)
}

fn tab_width(details: &[Detail]) -> i32 {
    2 * TAB_PAD + details.iter().map(detail_width).sum::<i32>() + DETAIL_GAP * (details.len() as i32 - 1).max(0)
}

fn has_room(details: &[Detail]) -> bool {
    details.iter().any(|d| matches!(d, Detail::Room(..)))
}

/// The tab's rows: one, or with the room, when the outdoor values do not
/// fit beside its digits in the box's width, the room on the first and
/// the outdoor values on the second.
fn tab_rows(details: &[Detail]) -> Vec<&[Detail]> {
    if has_room(details) && tab_width(details) > WEATHER_W as i32 && details.len() > 1 {
        vec![&details[..1], &details[1..]]
    } else {
        vec![details]
    }
}

/// Where the weather tab goes for these `details`, or `None` if there is
/// nothing to show: with the room, as wide as the weather box (a second row
/// when needed, see `tab_rows`); without, sized to fit them at its right end.
pub fn weather_tab_rect(details: &[Detail]) -> Option<Rectangle> {
    if details.is_empty() {
        return None;
    }
    let b = weather_rect();
    let (x, w, h) = if has_room(details) {
        let h = ROOM_TAB_H + TAB_ROW2_H * (tab_rows(details).len() as u32 - 1);
        (b.top_left.x, WEATHER_W as i32, h)
    } else {
        let w = tab_width(details);
        (b.top_left.x + b.size.width as i32 - w, w, TAB_H)
    };
    Some(Rectangle::new(Point::new(x, b.top_left.y - h as i32 + TAB_OVERLAP), Size::new(w as u32, h)))
}

/// The top of the weather: its tab for these values (`draw_weather_tab`),
/// else the box (where its error badge goes).
pub fn weather_top_rect(slot: Option<&HourSlot>, room: Option<(f32, f32)>) -> Rectangle {
    weather_tab_rect(&details(slot, room)).unwrap_or_else(weather_rect)
}

/// The room's temperature and humidity and the weather 4 h ahead (see
/// `details`): icons and values in one white tab sitting on the weather box.
pub fn draw_weather_tab(fb: &mut FrameBuffer, slot: Option<&HourSlot>, room: Option<(f32, f32)>) {
    let details = details(slot, room);
    let Some(r) = weather_tab_rect(&details) else { return };
    let mut t = frame(fb, &r, Backdrop::Solid);
    let pen = Pen { halo: false };
    // all texts of a row on one baseline; without the room as the small text set from 3 px below the top
    let mut base =
        if has_room(&details) { r.top_left.y + ROOM_TAB_H as i32 - ROOM_BASE } else { r.top_left.y + 3 + SMALL_FONT.get_ascent() as i32 };
    for row in tab_rows(&details) {
        let mut x = r.top_left.x + TAB_PAD;
        // the icons as high as the small text
        let icon_top = base - SMALL_FONT.get_ascent() as i32;
        for d in row {
            let (icon_w, texts) = detail_parts(d);
            match d {
                Detail::Humidity(_) => droplet_icon(&mut t, Point::new(x, icon_top)),
                Detail::Wind(_) => wind_icon(&mut t, Point::new(x, icon_top)),
                Detail::Room(..) => {}
            }
            if icon_w > 0 {
                x += icon_w + ICON_GAP;
            }
            for (s, font, paint) in texts {
                let at = Point::new(x, base);
                match paint {
                    Paint::Ink(ink) => pen.text_on(&mut t, font, &s, at, HorizontalAlignment::Left, ink),
                    Paint::Orange => pen.text_on(&mut Checker(&mut t), font, &s, at, HorizontalAlignment::Left, Ink::Red),
                }
                x += text_width(font, &s) + ROOM_GAP;
            }
            x += DETAIL_GAP - ROOM_GAP;
        }
        base += TAB_ROW2_H as i32;
    }
}

/// 9x12 blue droplet (humidity).
fn droplet_icon<D: DrawTarget<Color = Ink>>(t: &mut D, p: Point) {
    let blue = PrimitiveStyle::with_fill(Ink::Blue);
    let _ = Triangle::new(p + Point::new(4, 0), p + Point::new(0, 7), p + Point::new(8, 7)).into_styled(blue).draw(t);
    let _ = Circle::new(p + Point::new(0, 3), 9).into_styled(blue).draw(t);
}

/// 14x11 wind: three gusts, the top one curling up at its end.
fn wind_icon<D: DrawTarget<Color = Ink>>(t: &mut D, p: Point) {
    let line = PrimitiveStyle::with_stroke(Ink::Black, 1);
    let _ = Line::new(p + Point::new(0, 4), p + Point::new(9, 4)).into_styled(line).draw(t);
    let _ = Arc::with_center(p + Point::new(9, 2), 5, 270.0.deg(), 270.0.deg()).into_styled(line).draw(t);
    let _ = Line::new(p + Point::new(0, 7), p + Point::new(13, 7)).into_styled(line).draw(t);
    let _ = Line::new(p + Point::new(2, 10), p + Point::new(8, 10)).into_styled(line).draw(t);
}

/// Where the photo's date goes: the top-right corner of its screen area
/// (the whole screen, or one half for two tall photos side by side).
pub fn photo_date_rect(area: &Rectangle) -> Rectangle {
    const W: u32 = 120; // "30 Sep 2026" plus the outline, with room to spare
    const H: u32 = 20;
    let right = area.top_left.x + area.size.width as i32 - MARGIN as i32;
    // the screen's top-right corner is the battery's
    let right = if area.top_left.x + area.size.width as i32 >= WIDTH as i32 { right.min(battery_rect().top_left.x) } else { right };
    Rectangle::new(Point::new(right - W as i32, area.top_left.y + MARGIN as i32 - 4), Size::new(W, H))
}

/// The date a photo was taken, e.g. "7 Nov 2026": a small label without a box
/// (black, white outline), drawn into the stored photo screen.
pub fn draw_photo_date(fb: &mut FrameBuffer, area: &Rectangle, taken: Date) {
    let r = photo_date_rect(area);
    let mut t = fb.clipped(&r);
    let at = Point::new(r.top_left.x + r.size.width as i32 - 2, r.top_left.y + 2);
    Pen { halo: true }.text(&mut t, &SMALL_FONT, &taken.photo_label(), at, HorizontalAlignment::Right, Ink::Black);
}

/// Where the line after a firmware update goes: under the photo counter
/// (the top centre is a portrait photo's date).
pub fn update_notice_rect() -> Rectangle {
    let c = photo_counter_rect();
    Rectangle::new(Point::new(c.top_left.x, c.top_left.y + c.size.height as i32), Size::new(WIDTH - 2 * c.top_left.x as u32, c.size.height))
}

/// The update line ("Updated 28.11.2026 19:50 · version 112. …"): a small
/// label like the counter.
pub fn draw_update_notice(fb: &mut FrameBuffer, text: &str) {
    let r = update_notice_rect();
    let mut t = fb.clipped(&r);
    let at = Point::new(r.top_left.x + 2, r.top_left.y + 2);
    Pen { halo: true }.text(&mut t, &SMALL_FONT, text, at, HorizontalAlignment::Left, Ink::Black);
}

/// Where the photo counter (and the crossed-out Wi-Fi) goes: the screen's
/// top-left corner.
pub fn photo_counter_rect() -> Rectangle {
    const W: u32 = 85; // "20/20" and the Wi-Fi icon plus the outline, with room to spare
    const H: u32 = 20;
    Rectangle::new(Point::new(MARGIN as i32 - 2, MARGIN as i32 - 4), Size::new(W, H))
}

/// Sunrise and sunset, local `(hour, minute)`.
pub type SunTimes = ((u8, u8), (u8, u8));

/// Which stored photo is on the screen, e.g. "3/10" (a small label without a
/// box: black, white outline, like the photo's date): red when new photos of
/// the last sync failed to come; after it a crossed-out Wi-Fi icon when the
/// last sync had no Wi-Fi.
pub fn draw_photo_counter(fb: &mut FrameBuffer, n: u8, total: u8, no_wifi: bool, photos_failed: bool) {
    let r = photo_counter_rect();
    let mut t = fb.clipped(&r);
    let at = Point::new(r.top_left.x + 2, r.top_left.y + 2);
    let counter = format!("{n}/{total}");
    let ink = if photos_failed { Ink::Red } else { Ink::Black };
    Pen { halo: true }.text(&mut t, &SMALL_FONT, &counter, at, HorizontalAlignment::Left, ink);
    if no_wifi {
        no_wifi_icon(&mut t, at + Point::new(text_width(&SMALL_FONT, &counter) + 8, -1), true);
    }
}

/// The error badge's diameter.
const BADGE_D: u32 = 15;

/// Where the error badge of box `r` goes: on its top edge near the right
/// end, mostly above it (clear of the header's text).
pub fn badge_center(r: &Rectangle) -> Point {
    Point::new(r.top_left.x + r.size.width as i32 - 12, r.top_left.y - 5)
}

/// A red disc with a white "!", ringed in white to read on any photo, on
/// box `r`'s top edge: what the box shows was fetched before, its part of
/// the last sync failed.
pub fn draw_error_badge(fb: &mut FrameBuffer, r: &Rectangle) {
    let c = badge_center(r);
    let white = PrimitiveStyle::with_fill(Ink::White);
    let _ = Circle::with_center(c, BADGE_D + 2).into_styled(white).draw(fb);
    let _ = Circle::with_center(c, BADGE_D).into_styled(PrimitiveStyle::with_fill(Ink::Red)).draw(fb);
    // the stem and the dot of the "!"
    let _ = Rectangle::new(c + Point::new(-1, -5), Size::new(3, 7)).into_styled(white).draw(fb);
    let _ = Rectangle::new(c + Point::new(-1, 3), Size::new(3, 2)).into_styled(white).draw(fb);
}

/// Where the battery goes: the screen's top-right corner (the photo's date
/// moves left of it).
pub fn battery_rect() -> Rectangle {
    const W: u32 = BATTERY_W as u32 + 4; // the icon and its white plate
    const H: u32 = 20;
    Rectangle::new(Point::new(WIDTH as i32 - MARGIN as i32 + 2 - W as i32, MARGIN as i32 - 4), Size::new(W, H))
}

/// The battery icon, filled by `pct`: green, red below 20 %; over the fill
/// the days left (`battery::History::days_left`), e.g. "23d", or "--" until
/// they are known (the first day after a charge or a firmware without them).
pub fn draw_battery(fb: &mut FrameBuffer, pct: u8, days: Option<u16>) {
    let r = battery_rect();
    let mut t = fb.clipped(&r);
    // the icon's middle at the date's text middle
    battery_icon(&mut t, Point::new(r.top_left.x + 2, r.top_left.y + 10 - BATTERY_BODY.1 / 2), pct, days, true);
}

/// The battery icon's body (a little taller than the 14 px text, wide
/// enough for "999d" over the fill), and its tip.
const BATTERY_BODY: (i32, i32) = (44, 16);
const BATTERY_TIP: (i32, i32) = (3, 8);
/// The whole icon's width (body and tip).
const BATTERY_W: i32 = BATTERY_BODY.0 + BATTERY_TIP.0;

/// The battery warning in place of both boxes, along the bottom edge.
pub fn low_battery_rect() -> Rectangle {
    let (e, w) = (events_rect(), weather_rect());
    Rectangle::with_corners(e.top_left, w.bottom_right().unwrap_or(w.top_left))
}

/// Below the sync limit: a big empty battery in red and what to do, in a
/// white box where the calendar and weather boxes are.
pub fn draw_low_battery(fb: &mut FrameBuffer) {
    let r = low_battery_rect();
    let mut t = frame(fb, &r, Backdrop::Solid);
    let pen = Pen { halo: false };
    // 64x32 battery outline, a sliver of red charge
    let (bw, bh) = (64u32, 32u32);
    let text1 = "Battery low: please charge";
    let text2 = "Photos, weather and calendar update again once it is charged";
    let text_w = text_width(&TITLE_FONT, text1).max(text_width(&SMALL_FONT, text2));
    let x = r.top_left.x + (r.size.width as i32 - (bw as i32 + 6 + 24 + text_w)) / 2;
    let y = r.top_left.y + (r.size.height as i32 - bh as i32) / 2;
    let red = PrimitiveStyle::with_fill(Ink::Red);
    let _ = Rectangle::new(Point::new(x, y), Size::new(bw, bh)).into_styled(PrimitiveStyle::with_stroke(Ink::Red, 3)).draw(&mut t);
    let _ = Rectangle::new(Point::new(x + bw as i32, y + 9), Size::new(6, bh - 18)).into_styled(red).draw(&mut t);
    let _ = Rectangle::new(Point::new(x + 6, y + 6), Size::new(6, bh - 12)).into_styled(red).draw(&mut t);
    let tx = x + bw as i32 + 6 + 24;
    let mid = r.top_left.y + r.size.height as i32 / 2;
    pen.text(&mut t, &TITLE_FONT, text1, Point::new(tx, mid - 22), HorizontalAlignment::Left, Ink::Red);
    pen.text(&mut t, &SMALL_FONT, text2, Point::new(tx, mid + 6), HorizontalAlignment::Left, Ink::Black);
}

/// One person's spending box (`r`, a `spend_rect`): the name and the next
/// debit of all the cards, the debit without installments, and the latest
/// purchases (amount, merchant); `None` = not fetched yet. Amounts are in the
/// events' font, which has ₪.
pub fn draw_spend_box(fb: &mut FrameBuffer, r: &Rectangle, name: &str, spend: Option<&Spend>, backdrop: Backdrop) {
    let pen = Pen::new(backdrop);
    let o = r.top_left;
    let mut t = frame(fb, r, backdrop);
    let at = |x: i32, y: i32| o + Point::new(x, y);
    let (x, right) = (PAD, r.size.width as i32 - PAD);
    let _ = Line::new(at(x, RULE_Y), at(right, RULE_Y)).into_styled(PrimitiveStyle::with_stroke(Ink::Black, 1)).draw(&mut t);
    // texts clipped to their place in the box
    let cell =
        |x: i32, base: i32, w: i32| Rectangle::new(at(x - 1, base - TEXT_TOP - 1), Size::new(w.max(0) as u32 + 2, TEXT_H as u32 + 2));
    // the name in blue in the events header's title font ("Tomorrow"); one
    // in another script in the events' font, about as big
    let title = |t: &mut Clipped<FrameBuffer>, w: i32| {
        let mut t = t.clipped(&cell(x, HEADER_BASE, w));
        if name.chars().all(|c| u32::from(c) < 0x100) {
            pen.text_on(&mut t, &TITLE_FONT, name, at(x, HEADER_BASE), HorizontalAlignment::Left, Ink::Blue);
        } else {
            pen.mixed_on(&mut t, name, at(x, HEADER_BASE), Ink::Blue);
        }
    };
    let Some(s) = spend else {
        title(&mut t, right - x);
        pen.text_on(&mut t, &ROW_FONT, "unavailable", at(x, ROW_BASE), HorizontalAlignment::Left, Ink::Black);
        return;
    };
    // the name, and the next debit at the right
    let total = shekels(s.period);
    let total_w = row_width(&total);
    pen.row(&mut t, &total, at(right - total_w, HEADER_BASE), Ink::Black);
    title(&mut t, right - total_w - 6 - x);
    // the debit without installments
    let rest = shekels(s.without_installments());
    pen.text_on(&mut t, &ROW_FONT, "w/o inst.", at(x, ROW_BASE), HorizontalAlignment::Left, Ink::Black);
    pen.row(&mut t, &rest, at(right - row_width(&rest), ROW_BASE), Ink::Black);
    // the latest purchases: amounts at the left edge, the merchants after the widest
    let amounts: Vec<String> = s.last.iter().map(|p| shekels(p.amount)).collect();
    let amount_w = amounts.iter().map(|a| row_width(a)).max().unwrap_or(0);
    for (k, (p, amount)) in s.last.iter().zip(&amounts).enumerate() {
        let base = ROW_BASE + ROW_H * (k as i32 + 1);
        pen.row(&mut t, amount, at(x, base), Ink::Black);
        // a Hebrew name too long for its place loses its end, not its start
        let mx = x + amount_w + 6;
        let w = row_width(&p.merchant);
        let from = if w > right - mx && is_rtl(&p.merchant) { right - w } else { mx };
        pen.row(&mut t.clipped(&cell(mx, base, right - mx)), &p.merchant, at(from, base), Ink::Black);
    }
}

/// Width of row text (`Pen::row`).
fn row_width(s: &str) -> i32 {
    width_with_latin(s, &|piece| text_width(&ROW_FONT, piece))
}

/// Width of `s` in the small labels' font (the counter, the update line).
pub fn small_text_width(s: &str) -> i32 {
    text_width(&SMALL_FONT, s)
}

fn text_width(font: &FontRenderer, s: &str) -> i32 {
    font.get_rendered_dimensions(s, Point::zero(), VerticalPosition::Top).map_or(0, |d| d.advance.x)
}

/// 47x16 battery (`BATTERY_BODY`, `BATTERY_TIP`): outline, tip, fill by charge (green, red below 20 %);
/// full, the tip is green too; the `days` left in the middle ("--" unknown).
fn battery_icon<D: DrawTarget<Color = Ink>>(t: &mut D, p: Point, pct: u8, days: Option<u16>, plate: bool) {
    let ((bw, bh), (tw, th)) = (BATTERY_BODY, BATTERY_TIP);
    if plate {
        let _ = Rectangle::new(p - Point::new(1, 1), Size::new((BATTERY_W + 2) as u32, (bh + 2) as u32))
            .into_styled(PrimitiveStyle::with_fill(Ink::White))
            .draw(t);
    }
    let body = PrimitiveStyleBuilder::new().stroke_color(Ink::Black).stroke_width(1).fill_color(Ink::White).build();
    let _ = Rectangle::new(p, Size::new(bw as u32, bh as u32)).into_styled(body).draw(t);
    // the tip: green too once full
    let tip = if pct >= 100 { Ink::Green } else { Ink::Black };
    let _ = Rectangle::new(p + Point::new(bw, (bh - th) / 2), Size::new(tw as u32, th as u32))
        .into_styled(PrimitiveStyle::with_fill(tip))
        .draw(t);
    // the charge inside the outline, a pixel from it
    let full = (bw - 4) as u32;
    let w = (full * u32::from(pct.min(100)) + 50) / 100;
    if w > 0 {
        let ink = if pct < 20 { Ink::Red } else { Ink::Green };
        let _ = Rectangle::new(p + Point::new(2, 2), Size::new(w, (bh - 4) as u32)).into_styled(PrimitiveStyle::with_fill(ink)).draw(t);
    }
    let label = days.map_or_else(|| "--".to_string(), |d| format!("{d}d"));
    // a pixel below the middle: the digits' box has room for descenders
    let mid = p + Point::new(bw / 2, bh / 2 + 1);
    let _ = BATTERY_FONT.render_aligned(
        label.as_str(),
        mid,
        VerticalPosition::Center,
        HorizontalAlignment::Center,
        FontColor::Transparent(Ink::Black),
        t,
    );
}

/// 16x13 Wi-Fi signal (black) struck through in red: the last sync had no Wi-Fi.
fn no_wifi_icon<D: DrawTarget<Color = Ink>>(t: &mut D, p: Point, plate: bool) {
    if plate {
        let _ = Rectangle::new(p - Point::new(1, 1), Size::new(18, 15)).into_styled(PrimitiveStyle::with_fill(Ink::White)).draw(t);
    }
    let base = p + Point::new(8, 12);
    let bold = PrimitiveStyle::with_stroke(Ink::Black, 2);
    for d in [10, 18, 26] {
        let _ = Arc::with_center(base, d, 225.0.deg(), 90.0.deg()).into_styled(bold).draw(t);
    }
    let _ = Circle::with_center(base - Point::new(0, 1), 4).into_styled(PrimitiveStyle::with_fill(Ink::Black)).draw(t);
    let _ = Line::new(p + Point::new(1, 12), p + Point::new(15, 0)).into_styled(PrimitiveStyle::with_stroke(Ink::Red, 2)).draw(t);
}

/// 11x10 sunrise/sunset glyph: half sun on the horizon with an up/down arrow.
fn sun_glyph<D: DrawTarget<Color = Ink>>(t: &mut D, p: Point, up: bool, plate: bool) {
    if plate {
        let _ = Rectangle::new(p - Point::new(1, 1), Size::new(13, 12)).into_styled(PrimitiveStyle::with_fill(Ink::White)).draw(t);
    }
    // half disc above the horizon line
    let disc = PrimitiveStyleBuilder::new().fill_color(Ink::Yellow).stroke_color(Ink::Red).stroke_width(1).build();
    let _ = Circle::with_center(p + Point::new(5, 9), 9).into_styled(disc).draw(&mut t.clipped(&Rectangle::new(p, Size::new(11, 9))));
    let _ = Line::new(p + Point::new(0, 9), p + Point::new(10, 9)).into_styled(PrimitiveStyle::with_stroke(Ink::Black, 1)).draw(t);
    // arrow above the sun
    let tip = if up {
        (p + Point::new(5, 0), p + Point::new(2, 3), p + Point::new(8, 3))
    } else {
        (p + Point::new(5, 3), p + Point::new(2, 0), p + Point::new(8, 0))
    };
    let _ = Triangle::new(tip.0, tip.1, tip.2).into_styled(PrimitiveStyle::with_fill(Ink::Black)).draw(t);
}

/// Draws `icon` centred on `center`, inside an `ICON_SIZE` square.
/// `night` = moon phase: the sun is replaced by the moon.
/// Shapes are designed on a 40 px grid and scaled to `ICON_SIZE`.
pub fn draw_icon<D: DrawTarget<Color = Ink>>(target: &mut D, icon: Icon, center: Point, night: Option<f32>) {
    let half = (ICON_SIZE / 2) as i32;
    let square = Rectangle::new(center - Point::new(half, half), Size::new(ICON_SIZE, ICON_SIZE));
    let mut t = target.clipped(&square);
    let g = Grid { c: center };
    if night.is_some() {
        // night: each hour gets its own black sky tile, with stars when clear
        let _ = square.into_styled(PrimitiveStyle::with_fill(Ink::Black)).draw(&mut t);
        if matches!(icon, Icon::Clear | Icon::PartlyCloudy) {
            stars(&mut t, &g);
        }
    }
    let line_ink = if night.is_some() { Ink::White } else { Ink::Black };
    match icon {
        Icon::Clear => match night {
            Some(phase) => moon(&mut t, &g, (0, 0), 30, phase),
            None => sun(&mut t, &g, (0, 0), 18),
        },
        Icon::PartlyCloudy => {
            match night {
                Some(phase) => moon(&mut t, &g, (8, -8), 20, phase),
                None => sun(&mut t, &g, (8, -8), 13),
            }
            cloud(&mut t, &g, (-2, 5));
        }
        Icon::Cloudy => cloud(&mut t, &g, (0, 2)),
        Icon::Fog => {
            for (y, x0, x1) in [(-10, -14, 12), (-2, -17, 17), (6, -12, 15), (14, -16, 10)] {
                let _ = Line::new(g.p(x0, y), g.p(x1, y)).into_styled(PrimitiveStyle::with_stroke(line_ink, 2)).draw(&mut t);
            }
        }
        Icon::Drizzle => {
            cloud(&mut t, &g, (0, -3));
            for (x, y) in [(-8, 15), (1, 17), (10, 15)] {
                let _ = Circle::with_center(g.p(x, y), 4).into_styled(PrimitiveStyle::with_fill(Ink::Blue)).draw(&mut t);
            }
        }
        Icon::Rain => {
            cloud(&mut t, &g, (0, -3));
            drops(&mut t, &g, (0, 0));
        }
        Icon::Showers => {
            match night {
                Some(phase) => moon(&mut t, &g, (9, -9), 18, phase),
                None => sun(&mut t, &g, (9, -9), 12),
            }
            cloud(&mut t, &g, (-2, -2));
            drops(&mut t, &g, (-2, 1));
        }
        Icon::Thunder => {
            // a big zigzag bolt over the cloud's lower half (yellow, black
            // edge): seen at a glance, not mistaken for a cloud
            cloud(&mut t, &g, (0, -4));
            let edge = PrimitiveStyle::with_fill(Ink::Black);
            let fill = PrimitiveStyle::with_fill(Ink::Yellow);
            let upper = |dx: i32| Triangle::new(g.p(9 + dx, 1 - dx), g.p(-8 - dx, 13 + dx), g.p(3 + dx, 13 + dx));
            let lower = |dx: i32| Triangle::new(g.p(-3 - dx, 9 - dx), g.p(10 + dx, 9 - dx), g.p(-7 - dx, 21 + dx));
            for (style, grow) in [(edge, 2), (fill, 0)] {
                let _ = upper(grow).into_styled(style).draw(&mut t);
                let _ = lower(grow).into_styled(style).draw(&mut t);
            }
        }
        Icon::Snow => {
            cloud(&mut t, &g, (0, -3));
            for (x, y) in [(-8, 15), (1, 17), (10, 15)] {
                flake(&mut t, g.p(x, y));
            }
        }
    }
}

/// Maps the 40 px design grid onto `ICON_SIZE`.
struct Grid {
    c: Point,
}

impl Grid {
    fn k(&self, v: i32) -> i32 {
        v * ICON_SIZE as i32 / 40
    }
    fn p(&self, x: i32, y: i32) -> Point {
        self.c + Point::new(self.k(x), self.k(y))
    }
    fn d(&self, d: u32) -> u32 {
        (d * ICON_SIZE / 40).max(2)
    }
}

fn sun<D: DrawTarget<Color = Ink>>(t: &mut D, g: &Grid, at: (i32, i32), d: u32) {
    let c = g.p(at.0, at.1);
    let r = g.d(d) as f32 / 2.0;
    let ray = PrimitiveStyle::with_stroke(Ink::Red, 2);
    for k in 0..8 {
        let (s, co) = (k as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
        let from = c + Point::new((co * (r + 2.0)) as i32, (s * (r + 2.0)) as i32);
        let to = c + Point::new((co * (r + 5.0)) as i32, (s * (r + 5.0)) as i32);
        let _ = Line::new(from, to).into_styled(ray).draw(t);
    }
    let disc = PrimitiveStyleBuilder::new().fill_color(Ink::Yellow).stroke_color(Ink::Red).stroke_width(1).build();
    let _ = Circle::with_center(c, g.d(d)).into_styled(disc).draw(t);
}

/// The moon in its phase: lit part yellow, dark part black, thin outline.
/// Waxing (phase < 0.5) is lit on the right, waning on the left.
fn moon<D: DrawTarget<Color = Ink>>(t: &mut D, g: &Grid, at: (i32, i32), d: u32, phase: f32) {
    let c = g.p(at.0, at.1);
    let r = g.d(d) as f32 / 2.0;
    let k = (2.0 * std::f32::consts::PI * phase).cos();
    let ri = r.ceil() as i32;
    let pixels = (-ri..=ri).flat_map(|dy| (-ri..=ri).map(move |dx| (dx, dy))).filter_map(|(dx, dy)| {
        let (x, y) = ((dx as f32 + 0.5) / r, (dy as f32 + 0.5) / r);
        if x * x + y * y > 1.0 {
            return None;
        }
        let edge = (1.0 - y * y).max(0.0).sqrt();
        let lit = if phase < 0.5 { x >= k * edge } else { x <= -k * edge };
        Some(Pixel(c + Point::new(dx, dy), if lit { Ink::Yellow } else { Ink::Black }))
    });
    let _ = t.draw_iter(pixels);
    // the dark side vanishes in the black sky; a blue ring keeps the disc visible
    let _ = Circle::with_center(c, g.d(d) + 1).into_styled(PrimitiveStyle::with_stroke(Ink::Blue, 1)).draw(t);
}

/// A few stars in the corners of a night tile (clear of the moon).
fn stars<D: DrawTarget<Color = Ink>>(t: &mut D, g: &Grid) {
    let white = PrimitiveStyle::with_fill(Ink::White);
    // small crosses
    for (x, y) in [(-16, -15), (15, 13)] {
        let c = g.p(x, y);
        let _ = Rectangle::new(c - Point::new(1, 0), Size::new(3, 1)).into_styled(white).draw(t);
        let _ = Rectangle::new(c - Point::new(0, 1), Size::new(1, 3)).into_styled(white).draw(t);
    }
    // single dots, one yellow
    for (x, y, ink) in [(14, -16, Ink::White), (-15, 15, Ink::White), (-17, 2, Ink::Yellow), (17, -3, Ink::White)] {
        let _ = t.draw_iter([Pixel(g.p(x, y), ink)]);
    }
}

/// A cloud as the union of three puffs and a base, with a black outline:
/// draw every part black and slightly bigger, then every part white on top.
fn cloud<D: DrawTarget<Color = Ink>>(t: &mut D, g: &Grid, at: (i32, i32)) {
    let (cx, cy) = at;
    let puffs = [((cx - 8, cy + 2), 16u32), ((cx + 1, cy - 4), 22), ((cx + 10, cy + 3), 14)];
    let base = Rectangle::with_corners(g.p(cx - 16, cy + 2), g.p(cx + 17, cy + 10));
    for (ink, grow) in [(Ink::Black, 2i32), (Ink::White, 0)] {
        let fill = PrimitiveStyle::with_fill(ink);
        for ((x, y), d) in puffs {
            let _ = Circle::with_center(g.p(x, y), g.d(d) + 2 * grow as u32).into_styled(fill).draw(t);
        }
        let _ = base.offset(grow).into_styled(fill).draw(t);
    }
}

fn drops<D: DrawTarget<Color = Ink>>(t: &mut D, g: &Grid, at: (i32, i32)) {
    for x in [-8, 1, 10] {
        let _ = Line::new(g.p(at.0 + x, at.1 + 12), g.p(at.0 + x - 3, at.1 + 19))
            .into_styled(PrimitiveStyle::with_stroke(Ink::Blue, 2))
            .draw(t);
    }
}

fn flake<D: DrawTarget<Color = Ink>>(t: &mut D, c: Point) {
    let s = PrimitiveStyle::with_stroke(Ink::Blue, 1);
    for (dx, dy) in [(2, 0), (0, 2), (2, 2), (2, -2)] {
        let _ = Line::new(c - Point::new(dx, dy), c + Point::new(dx, dy)).into_styled(s).draw(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(temp: f32) -> Vec<HourSlot> {
        (0..crate::weather::OFFSETS.len() as u8)
            .map(|i| HourSlot {
                hour: 6 + 2 * i,
                temp_c: temp + f32::from(i),
                precip_pct: i * 10,
                uv: 0.0,
                is_day: true,
                moon: 0.0,
                icon: Icon::Rain,
                humidity_pct: Some(60 + i),
                wind_kmh: Some(10.0 + f32::from(i)),
            })
            .collect()
    }

    fn events(n: usize) -> Vec<DayEvent> {
        let mut v = vec![DayEvent { start: None, end: None, title: "ДР у друга".into() }];
        let titles = ["Иврит / Язык (שפה) - учитель", "Математика (חשבון)", "Акробатика", "Музыка", "תור טלפוני", "Наука"];
        for i in 1..n {
            v.push(DayEvent { start: Some((7 + i as u8, 30)), end: Some((8 + i as u8, 15)), title: titles[(i - 1) % titles.len()].into() });
        }
        v.truncate(n);
        v
    }

    fn weather(forecast: Option<&[HourSlot]>) -> FrameBuffer {
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_weather_box(&mut fb, forecast.map(|s| s.iter()), None, None, Backdrop::Solid);
        fb
    }

    fn refs(ev: &[DayEvent]) -> Vec<&DayEvent> {
        ev.iter().collect()
    }

    fn agenda(ev: Option<&[DayEvent]>) -> FrameBuffer {
        let mut fb = FrameBuffer::new(Ink::Green);
        let ev = ev.map(refs);
        draw_events_box(
            &mut fb,
            &EventsInfo { date: "Wed 25 Nov", status: "Tel Aviv 06:00", events: ev.as_deref(), tomorrow: false, sun: None },
            Backdrop::Solid,
        );
        fb
    }

    fn inside(r: &Rectangle, x: u32, y: u32) -> bool {
        r.contains(Point::new(x as i32, y as i32))
    }

    fn untouched_outside(fb: &FrameBuffer, r: &Rectangle) {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                if !inside(r, x, y) {
                    assert_eq!(fb.get(x, y), Ink::Green, "pixel ({x},{y}) outside the box changed");
                }
            }
        }
    }

    fn ink_in_body(fb: &FrameBuffer, r: &Rectangle, from_y: u32) -> bool {
        let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
        (from_y..r.size.height - 3).any(|dy| (3..r.size.width - 3).any(|dx| fb.get(x0 + dx, y0 + dy) == Ink::Black))
    }

    #[test]
    fn rain_shows_only_above_zero_otherwise_high_uv() {
        let s = |precip_pct, uv| HourSlot {
            hour: 12,
            temp_c: 30.0,
            precip_pct,
            uv,
            is_day: true,
            moon: 0.0,
            icon: Icon::Clear,
            humidity_pct: None,
            wind_kmh: None,
        };
        assert_eq!(rain_or_uv(&s(0, 2.0)), None, "no rain, low UV: empty");
        assert_eq!(rain_or_uv(&s(30, 2.0)), Some(("30%".into(), Ink::Blue)));
        assert_eq!(rain_or_uv(&s(0, 7.4)), Some(("UV 7".into(), Ink::Red)));
        assert_eq!(rain_or_uv(&s(0, 6.0)), Some(("UV 6".into(), Ink::Red)));
        assert_eq!(rain_or_uv(&s(0, 5.9)), None);
        assert_eq!(rain_or_uv(&s(20, 9.0)), Some(("20%".into(), Ink::Blue)), "rain wins");
    }

    #[test]
    fn photo_date_sits_in_the_top_right_corner_of_its_photo() {
        let half = (WIDTH - crate::screen::GAP) / 2;
        let right = Rectangle::new(Point::new((WIDTH - half) as i32, 0), Size::new(half, HEIGHT));
        for area in [Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT)), Rectangle::new(Point::zero(), Size::new(half, HEIGHT)), right]
        {
            let mut fb = FrameBuffer::new(Ink::Green);
            draw_photo_date(&mut fb, &area, Date { year: 2026, month: 11, day: 7 });
            let corner = photo_date_rect(&area);
            assert!(corner.top_left.x >= area.top_left.x && corner.bottom_right().unwrap().x < area.top_left.x + area.size.width as i32);
            assert!(corner.size.width < 150 && corner.size.height < 30, "a small label: {corner:?}");
            untouched_outside(&fb, &corner);
            let drawn = |ink| (0..HEIGHT).any(|y| (0..WIDTH).any(|x| fb.get(x, y) == ink));
            assert!(drawn(Ink::Black) && drawn(Ink::White), "black text with a white outline");
            // right-aligned to the photo's right edge (left of the battery), at the top
            let room = area.top_left.x + area.size.width as i32 - corner.bottom_right().unwrap().x;
            assert!(corner.top_left.y < 20 && room < 20 + battery_rect().size.width as i32);
        }
    }

    #[test]
    fn photo_counter_sits_in_the_top_left_corner() {
        let draw = |n, total| {
            let mut fb = FrameBuffer::new(Ink::Green);
            draw_photo_counter(&mut fb, n, total, false, false);
            fb
        };
        let fb = draw(3, 10);
        let r = photo_counter_rect();
        untouched_outside(&fb, &r);
        assert!(r.top_left.x < 20 && r.top_left.y < 20 && r.size.width < 100 && r.size.height < 30, "{r:?}");
        let drawn = |ink| (0..HEIGHT).any(|y| (0..WIDTH).any(|x| fb.get(x, y) == ink));
        assert!(drawn(Ink::Black) && drawn(Ink::White), "black text with a white outline");
        assert_ne!(fb.as_bytes(), draw(4, 10).as_bytes());
        untouched_outside(&draw(20, 20), &r);
        // no Wi-Fi: the crossed-out Wi-Fi after it, in red, inside the same corner
        let red = |fb: &FrameBuffer, xs: std::ops::Range<u32>| (0..HEIGHT).any(|y| xs.clone().any(|x| fb.get(x, y) == Ink::Red));
        let after = (r.top_left.x + 2 + text_width(&SMALL_FONT, "20/20")) as u32;
        let mut no_wifi = FrameBuffer::new(Ink::Green);
        draw_photo_counter(&mut no_wifi, 20, 20, true, false);
        untouched_outside(&no_wifi, &r);
        assert!(red(&no_wifi, after..WIDTH) && !red(&no_wifi, 0..after));
        assert!(!red(&draw(20, 20), 0..WIDTH));
        // photos that did not come: the counter itself red
        let mut photos = FrameBuffer::new(Ink::Green);
        draw_photo_counter(&mut photos, 20, 20, false, true);
        untouched_outside(&photos, &r);
        assert!(red(&photos, 0..after) && !red(&photos, after..WIDTH));
    }

    #[test]
    fn error_badges_sit_on_the_top_edge_of_their_box_inside_the_screen() {
        let boxes = [events_rect(), spend_rect(0, 2), spend_rect(1, 2), weather_rect(), weather_top_rect(None, Some((22.0, 60.0)))];
        for r in boxes {
            let mut fb = FrameBuffer::new(Ink::Green);
            draw_error_badge(&mut fb, &r);
            let c = badge_center(&r);
            let half = (BADGE_D / 2 + 1) as i32;
            let area = Rectangle::new(c - Point::new(half, half), Size::new(2 * half as u32 + 1, 2 * half as u32 + 1));
            untouched_outside(&fb, &area);
            assert!(area.top_left.x >= 0 && area.bottom_right().unwrap().x < WIDTH as i32, "{r:?}");
            assert!((area.top_left.y..r.top_left.y).len() > 4 && area.bottom_right().unwrap().y > r.top_left.y, "on the edge: {r:?}");
            assert!(c.x > r.top_left.x + r.size.width as i32 / 2, "at the right end: {r:?}");
            assert_eq!(fb.get(c.x as u32, c.y as u32 - 3), Ink::White, "the \"!\"");
            assert_eq!(fb.get(c.x as u32 - 4, c.y as u32), Ink::Red);
        }
    }

    fn ahead(humidity_pct: Option<u8>, wind_kmh: Option<f32>) -> HourSlot {
        HourSlot { precip_pct: 100, humidity_pct, wind_kmh, ..slots(14.0)[2].clone() }
    }

    #[test]
    fn tab_shows_humidity_and_wind_not_precipitation() {
        let h = |s: &str| Detail::Humidity(s.into());
        let w = |s: &str| Detail::Wind(s.into());
        assert_eq!(details(Some(&ahead(Some(85), Some(41.4))), None), [h("85%"), w("41 km/h")]);
        assert_eq!(details(Some(&ahead(None, Some(30.0))), None), [w("30 km/h")], "unknown values are left out");
        assert_eq!(details(Some(&ahead(None, None)), None), []);
    }

    #[test]
    fn tab_shows_only_unusual_values() {
        let h = |s: &str| Detail::Humidity(s.into());
        let w = |s: &str| Detail::Wind(s.into());
        assert_eq!(details(Some(&ahead(Some(61), Some(11.0))), None), [], "normal humidity, light wind: no tab");
        assert_eq!(details(Some(&ahead(Some(75), Some(29.9))), None), []);
        assert_eq!(details(Some(&ahead(Some(50), Some(0.0))), None), []);
        assert_eq!(details(Some(&ahead(Some(49), Some(12.0))), None), [h("49%")], "dry");
        assert_eq!(details(Some(&ahead(Some(76), Some(12.0))), None), [h("76%")], "muggy");
        assert_eq!(details(Some(&ahead(Some(60), Some(35.0))), None), [w("35 km/h")], "windy");
    }

    #[test]
    fn a_tab_too_wide_for_the_box_leaves_the_outdoor_humidity_out() {
        let d = details(Some(&ahead(Some(100), Some(99.0))), None);
        assert!(weather_tab_rect(&d).unwrap().size.width <= weather_rect().size.width, "{d:?}");
        assert_eq!(details(Some(&ahead(Some(90), Some(45.0))), None), [Detail::Humidity("90%".into()), Detail::Wind("45 km/h".into())]);
    }

    /// The tab drawn with the room in it (`slot`: the hour ahead), and where it goes.
    fn room(c: f32, rh: f32, slot: Option<&HourSlot>) -> (FrameBuffer, Rectangle) {
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_weather_tab(&mut fb, slot, Some((c, rh)));
        (fb, weather_tab_rect(&details(slot, Some((c, rh)))).unwrap())
    }

    fn count_in(fb: &FrameBuffer, r: &Rectangle, ink: Ink) -> usize {
        (0..r.size.height)
            .flat_map(|y| (0..r.size.width).map(move |x| (x, y)))
            .filter(|&(x, y)| fb.get(r.top_left.x as u32 + x, r.top_left.y as u32 + y) == ink)
            .count()
    }

    #[test]
    fn tab_shows_the_room_first_then_the_outdoor_values() {
        let (h, w) = (|s: &str| Detail::Humidity(s.into()), |s: &str| Detail::Wind(s.into()));
        let room = Some((22.4, 73.6));
        assert_eq!(details(None, room), [Detail::Room(22, 74)], "no forecast: the room still");
        assert_eq!(details(Some(&ahead(Some(61), Some(11.0))), room), [Detail::Room(22, 74)], "a normal day: the room still");
        assert_eq!(details(Some(&ahead(Some(85), Some(41.4))), room), [Detail::Room(22, 74), h("85%"), w("41 km/h")]);
        assert_eq!(details(Some(&ahead(Some(90), Some(45.0))), Some((-0.6, 100.4))), [Detail::Room(-1, 100), h("90%"), w("45 km/h")]);
        assert_eq!(details(Some(&ahead(Some(61), None)), None), [], "no sensor reading: nothing for the room");
    }

    #[test]
    fn tab_with_the_room_is_as_wide_as_the_weather_box() {
        let (fb, r) = room(22.4, 73.6, None);
        untouched_outside(&fb, &r);
        let b = weather_rect();
        assert_eq!((r.top_left.x, r.size.width), (b.top_left.x, b.size.width), "the box's left edge and width");
        assert_eq!(r.size.height, ROOM_TAB_H, "one row");
        assert_eq!(r.top_left.y + r.size.height as i32, b.top_left.y + TAB_OVERLAP, "on the box's top border");
        assert_eq!(count_in(&fb, &r, Ink::Green), 0, "white box, no photo inside");
        assert!(count_in(&fb, &r, Ink::Black) > 100, "outline and digits");
        assert_ne!(fb.as_bytes(), room(23.0, 73.6, None).0.as_bytes(), "the temperature");
        assert_ne!(fb.as_bytes(), room(22.4, 72.0, None).0.as_bytes(), "the humidity");
    }

    #[test]
    fn room_digits_are_bigger_than_the_tab_text() {
        assert!(ROOM_FONT.get_ascent() > SMALL_FONT.get_ascent() + 2);
    }

    #[test]
    fn one_tab_holds_the_room_and_the_outdoor_values_on_a_second_row_when_needed() {
        let b = weather_rect();
        // the outdoor humidity fits beside the room: one row
        let beside = ahead(Some(90), None);
        let (_, r) = room(22.0, 74.0, Some(&beside));
        assert_eq!(tab_rows(&details(Some(&beside), Some((22.0, 74.0)))).len(), 1);
        assert_eq!(r.size.height, ROOM_TAB_H);
        for (c, rh) in [(22.0, 74.0), (-10.0, 100.0), (35.0, 100.0)] {
            let slot = ahead(Some(100), Some(99.0));
            let d = details(Some(&slot), Some((c, rh)));
            assert_eq!(tab_rows(&d).len(), 2, "wind does not fit beside the room: {d:?}");
            assert!(tab_rows(&d).iter().all(|row| tab_width(row) <= WEATHER_W as i32), "each row fits: {d:?}");
            let (fb, r) = room(c, rh, Some(&slot));
            assert_eq!((r.top_left.x, r.size.width), (b.top_left.x, b.size.width), "as wide as the box");
            assert_eq!(r.size.height, ROOM_TAB_H + TAB_ROW2_H, "a second row");
            assert_eq!(r.top_left.y + r.size.height as i32, b.top_left.y + TAB_OVERLAP, "on the box's top border");
            untouched_outside(&fb, &r);
            assert_eq!(count_in(&fb, &r, Ink::Green), 0, "one white box");
            assert!(count_in(&fb, &r, Ink::Blue) > 20, "the outdoor droplet");
        }
    }

    #[test]
    fn room_humidity_is_bold_red_when_damp_bold_orange_when_dry() {
        // the tab's pixels: (any red, any yellow, black ones, red and yellow ones)
        let ink_of = |rh: f32| {
            let (fb, r) = room(22.0, rh, None);
            let n = |ink| count_in(&fb, &r, ink);
            (n(Ink::Red) > 0, n(Ink::Yellow) > 0, n(Ink::Black), n(Ink::Red) + n(Ink::Yellow))
        };
        let normal = ink_of(70.0);
        assert!(!normal.0 && !normal.1, "normal: black");
        assert!(!ink_of(80.0).0 && !ink_of(60.0).1, "the limits are normal");
        assert!(ink_of(81.0).0 && !ink_of(81.0).1, "damp: red");
        assert!(ink_of(59.0).0 && ink_of(59.0).1, "dry: orange (red and yellow)");
        // the black of the plain humidity: the normal tab's less the
        // coloured one's (where only the temperature and outline are black)
        let plain = ink_of(80.0).2 - ink_of(81.0).2;
        assert!(ink_of(81.0).3 > plain, "bold: thicker than {plain} px");
        assert!(ink_of(59.0).3 > plain, "dry bold too: thicker than {plain} px");
    }

    #[test]
    fn tab_sits_on_the_weather_box_right_end() {
        let (b, wide) = (weather_rect(), details(Some(&ahead(Some(100), Some(188.0))), None));
        let r = weather_tab_rect(&wide).unwrap();
        assert_eq!(r.bottom_right().unwrap().x, b.bottom_right().unwrap().x, "right edges line up");
        assert_eq!(r.top_left.y + r.size.height as i32, b.top_left.y + TAB_OVERLAP, "on the box's top border");
        let narrow = weather_tab_rect(&details(Some(&ahead(Some(95), None)), None)).unwrap();
        assert!(narrow.size.width < r.size.width, "sized to what it shows");
        assert_eq!(weather_tab_rect(&[]), None);
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_weather_tab(&mut fb, Some(&ahead(Some(100), Some(188.0))), None);
        untouched_outside(&fb, &r);
        let blue = (0..r.size.height).flat_map(|y| (0..r.size.width).map(move |x| (x, y)));
        let count = |ink| blue.clone().filter(|&(x, y)| fb.get(r.top_left.x as u32 + x, r.top_left.y as u32 + y) == ink).count();
        assert!(count(Ink::Blue) > 20, "droplet");
        assert_eq!(count(Ink::Green), 0, "white box, no photo inside");
        let mut none = FrameBuffer::new(Ink::Green);
        draw_weather_tab(&mut none, Some(&ahead(None, None)), None);
        assert_eq!(none.as_bytes(), FrameBuffer::new(Ink::Green).as_bytes(), "nothing to show: no tab");
    }

    #[test]
    fn weather_hours_are_full_times() {
        assert_eq!(hour_label(6), "06:00");
        assert_eq!(hour_label(14), "14:00");
    }

    #[test]
    fn event_times_show_start_and_end() {
        let e = |start, end| DayEvent { start, end, title: String::new() };
        assert_eq!(event_time_label(&e(Some((13, 0)), Some((14, 0)))), "13:00-14:00");
        assert_eq!(event_time_label(&e(Some((8, 5)), Some((8, 50)))), "08:05-08:50");
        assert_eq!(event_time_label(&e(Some((22, 0)), None)), "22:00-...");
        assert_eq!(event_time_label(&e(None, None)), "all day");
    }

    #[test]
    fn times_are_set_tight_around_the_dash() {
        for label in ["13:00-14:00", "08:05-08:50", "22:00-..."] {
            let p = time_pieces(label);
            assert_eq!(p.iter().map(|&(s, _)| s).collect::<String>(), label);
            for w in p.windows(2) {
                let ((a, ax), (b, bx)) = (w[0], w[1]);
                assert_eq!(bx + ink_span(b).0 - (ax + ink_span(a).1), TIME_DASH_GAP, "{label}: {a:?} to {b:?}");
            }
            assert!(time_width(label) < text_width(&ROW_FONT, label), "{label} is narrower than the font sets it");
        }
        assert_eq!(time_pieces("all day"), vec![("all day", 0)]);
        assert!(time_width("00:00-00:00") >= time_width("11:11-11:11"), "the widest label sets the column");
    }

    #[test]
    fn long_titles_take_two_rows_cut_between_words() {
        let w = 120;
        assert_eq!(wrap_title("Music", w, 2), vec!["Music"], "fits: one row");
        assert_eq!(wrap_title("Dentist appointment downtown", w, 1), vec!["Dentist appointment downtown"], "no room: clipped");
        let two = wrap_title("Dentist appointment downtown", w, 2);
        assert_eq!(two.len(), 2);
        assert!(row_width(&two[0]) <= w && !two[0].ends_with(' ') && !two[1].starts_with(' '));
        assert_eq!(format!("{} {}", two[0], two[1]), "Dentist appointment downtown");
        // one long word: cut where the row ends
        let word = wrap_title("Supercalifragilisticexpialidocious", w, 2);
        assert!(row_width(&word[0]) <= w && word.concat() == "Supercalifragilisticexpialidocious", "{word:?}");
    }

    #[test]
    fn a_wrapped_row_keeps_the_titles_direction() {
        let w = title_column().1;
        let two = wrap_title("Иврит / Язык (שפה) - учитель", w, 2);
        assert_eq!(two[1].chars().next(), Some(LRM), "{two:?}");
        assert!(!is_rtl(&two[1]));
        let he = wrap_title("תור טלפוני לד\"ר כהן ופגישה ארוכה Dr Cohen", w, 2);
        assert!(is_rtl(&he[1]), "{he:?}");
    }

    #[test]
    fn spare_rows_let_a_long_title_wrap() {
        let long = |n| {
            let mut v = events(n);
            v[0].title = "Very long title that cannot fit in one row".into();
            v[1].title = "Music".into();
            v
        };
        let rows_used = |fb: &FrameBuffer| {
            let r = events_rect();
            let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
            (0..EVENT_ROWS as i32)
                .filter(|i| {
                    let top = (ROW_BASE + ROW_H * i - 12) as u32;
                    (top..top + 12).any(|dy| (3..r.size.width - 3).any(|dx| fb.get(x0 + dx, y0 + dy) == Ink::Black))
                })
                .count()
        };
        assert_eq!(rows_used(&agenda(Some(&long(2)))), 3, "the title's second row");
        assert_eq!(rows_used(&agenda(Some(&long(4)))), 4, "no spare row: still four events");
    }

    #[test]
    fn the_boxes_in_a_row_cover_at_most_21_percent() {
        let (e, w) = (events_rect(), weather_rect());
        let (c, d) = (spend_rect(0, 2), spend_rect(1, 2));
        for r in [c, d, w] {
            assert_eq!((r.top_left.y, r.size.height), (e.top_left.y, e.size.height), "one row, one height");
        }
        // two spending boxes fill the row; one is centred in it
        let gap = |a: &Rectangle, b: &Rectangle| b.top_left.x - (a.top_left.x + a.size.width as i32);
        assert_eq!([gap(&e, &c), gap(&c, &d), gap(&d, &w)], [BOX_GAP as i32; 3]);
        let one = spend_rect(0, 1);
        assert!((gap(&e, &one) - gap(&one, &w)).abs() <= 1, "centred (to the pixel)");
        let left_margin = e.top_left.x;
        let right_margin = WIDTH as i32 - 1 - w.bottom_right().unwrap().x;
        assert_eq!(left_margin, right_margin, "not symmetric");
        let bottom = HEIGHT as i32 - 1 - e.bottom_right().unwrap().y;
        assert!((0..=16).contains(&bottom), "not at the bottom: {bottom}");
        // with the weather tab at its largest (the room, up to 99 km/h; the rows it shares with the box count once)
        let widest = details(Some(&ahead(Some(100), Some(99.0))), Some((-10.0, 100.0)));
        let tab = weather_tab_rect(&widest).unwrap();
        assert!(tab.top_left.x >= w.top_left.x, "the tab stays over the weather box");
        let covered = [e, c, d, w].iter().map(|r| r.size.width * r.size.height).sum::<u32>()
            + tab.size.width * (tab.size.height - TAB_OVERLAP as u32);
        // 20 % for the boxes and the outdoor tab; the room's big digits in it add up to 1 % more
        assert!(covered * 100 <= WIDTH * HEIGHT * 21, "boxes cover {covered} px, more than 21 %");
    }

    fn spending(r: &Rectangle, name: &str, spend: Option<&Spend>) -> FrameBuffer {
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_spend_box(&mut fb, r, name, spend, Backdrop::Solid);
        fb
    }

    fn spend_of(last: &[(i64, &str)]) -> Spend {
        let date = Date { year: 2026, month: 12, day: 1 };
        let last = last.iter().map(|&(amount, m)| crate::spend::Purchase { date, minute: 0, amount, merchant: m.into() }).collect();
        Spend { period: 1_234_567, installments: 123_456, last }
    }

    #[test]
    fn a_spend_box_stays_inside_and_shows_its_person() {
        let r = spend_rect(1, 2);
        let s = spend_of(&[(10_000, "BIT >corner shop ISR"), (2_880, "מאפייה דוגמה"), (505, "קפה 6 דוגמה בע\"מ")]);
        let fb = spending(&r, "Avi", Some(&s));
        untouched_outside(&fb, &r);
        let (x, y) = (r.top_left.x as u32, r.top_left.y as u32);
        assert_eq!(fb.get(x + 3, y + 3), Ink::White, "solid background");
        assert!(ink_in_body(&fb, &r, 26));
        let blue = (0..r.size.height).any(|dy| (0..r.size.width).any(|dx| fb.get(x + dx, y + dy) == Ink::Blue));
        assert!(blue, "the name in blue");
        let other = spend_of(&[(4_500, "Supermarket with a very long name indeed")]);
        assert_ne!(fb.as_bytes(), spending(&r, "Avi", Some(&other)).as_bytes());
        // not fetched yet: still a message
        let none = spending(&r, "Avi", None);
        untouched_outside(&none, &r);
        assert!(ink_in_body(&none, &r, 26));
    }

    #[test]
    fn four_rows_of_big_text_fit_under_the_header() {
        const LAST_BOTTOM: i32 = ROW_BASE + ROW_H * (EVENT_ROWS as i32 - 1) + (TEXT_H - TEXT_TOP);
        const { assert!(LAST_BOTTOM <= BOX_H as i32 - 2, "the last row ends below the box") };
        const { assert!(ROW_BASE - TEXT_TOP > RULE_Y, "the first row starts above the rule") };
        // the text is as tall as it looks: Helvetica's capitals and the events' font's
        let cap = |f: &FontRenderer| {
            -f.get_rendered_dimensions("H", Point::zero(), VerticalPosition::Baseline).unwrap().bounding_box.unwrap().top_left.y
        };
        assert!(cap(&ROW_FONT) <= TEXT_TOP && ASCENT <= TEXT_TOP + 4);
    }

    #[test]
    fn the_events_header_fits_at_its_widest() {
        // the date on the left; right to left (see `draw_events_box`) the
        // sunset and sunrise (time, 1, glyph 11, `SUN_GAP` each), 4 px apart
        let sun = 2 * (text_width(&SMALL_FONT, "00:00") + 1 + 11) + SUN_GAP;
        for day in ["Wed 30", "Tomorrow"] {
            let need = EVENTS_PAD + text_width(&TITLE_FONT, day) + 4 + sun + PAD;
            assert!(need <= EVENTS_W as i32, "{day:?} needs {need} px");
        }
    }

    #[test]
    fn weather_box_stays_inside_and_covers_the_photo() {
        let s = slots(14.0);
        let fb = weather(Some(&s));
        let r = weather_rect();
        untouched_outside(&fb, &r);
        let (x, y) = (r.top_left.x as u32, r.top_left.y as u32);
        assert_eq!(fb.get(x, y), Ink::Black, "border");
        assert_eq!(fb.get(x + 3, y + 3), Ink::White, "background");
        let no_photo = (0..r.size.height).all(|dy| (0..r.size.width).all(|dx| fb.get(x + dx, y + dy) != Ink::Green));
        assert!(no_photo, "box background must cover the photo");
    }

    #[test]
    fn forecast_values_are_rendered() {
        let (a, b) = (slots(14.0), slots(-3.0));
        assert_ne!(weather(Some(&a)).as_bytes(), weather(Some(&b)).as_bytes());
    }

    #[test]
    fn missing_weather_still_draws_a_message() {
        assert!(ink_in_body(&weather(None), &weather_rect(), 30));
    }

    #[test]
    fn events_box_stays_inside_and_covers_the_photo() {
        let ev = events(3);
        let fb = agenda(Some(&ev));
        let r = events_rect();
        untouched_outside(&fb, &r);
        let (x, y) = (r.top_left.x as u32, r.top_left.y as u32);
        assert_eq!(fb.get(x, y), Ink::Black, "border");
        let no_photo = (0..r.size.height).all(|dy| (0..r.size.width).all(|dx| fb.get(x + dx, y + dy) != Ink::Green));
        assert!(no_photo, "box background must cover the photo");
    }

    #[test]
    fn events_are_listed() {
        let ev = events(3);
        assert_ne!(agenda(Some(&ev)).as_bytes(), agenda(Some(&[])).as_bytes());
        assert!(ink_in_body(&agenda(Some(&ev)), &events_rect(), 26));
    }

    #[test]
    fn overflow_shows_how_many_more() {
        // 6 vs 7 events: same first lines, different "+N more"
        let (six, seven) = (events(6), events(7));
        assert_ne!(agenda(Some(&six)).as_bytes(), agenda(Some(&seven)).as_bytes());
        // exactly EVENT_ROWS events fit without a "more" line, so one more changes the last line
        let (fit, over) = (events(EVENT_ROWS), events(EVENT_ROWS + 1));
        assert_ne!(agenda(Some(&fit)).as_bytes(), agenda(Some(&over)).as_bytes());
    }

    #[test]
    fn empty_day_and_missing_calendar_show_a_message() {
        assert!(ink_in_body(&agenda(Some(&[])), &events_rect(), 26));
        assert!(ink_in_body(&agenda(None), &events_rect(), 26));
        assert_ne!(agenda(Some(&[])).as_bytes(), agenda(None).as_bytes());
    }

    #[test]
    fn clear_boxes_let_the_photo_show_through() {
        let s = slots(14.0);
        let ev = events(3);
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_weather_box(&mut fb, Some(s.iter()), None, None, Backdrop::Clear);
        let ev = refs(&ev);
        draw_events_box(
            &mut fb,
            &EventsInfo { date: "Wed 25 Nov", status: "x", events: Some(&ev), tomorrow: false, sun: None },
            Backdrop::Clear,
        );
        for r in [weather_rect(), events_rect()] {
            untouched_outside_both(&fb);
            let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
            let count = |ink| {
                (0..r.size.height)
                    .flat_map(|dy| (0..r.size.width).map(move |dx| (dx, dy)))
                    .filter(|&(dx, dy)| fb.get(x0 + dx, y0 + dy) == ink)
                    .count()
            };
            let area = (r.size.width * r.size.height) as usize;
            assert!(count(Ink::Green) > area / 2, "photo should mostly show through");
            assert!(count(Ink::Black) > 200, "text and border");
            assert!(count(Ink::White) > 200, "white outline around text");
        }
    }

    fn untouched_outside_both(fb: &FrameBuffer) {
        let (e, w) = (events_rect(), weather_rect());
        for y in (0..HEIGHT).step_by(7) {
            for x in (0..WIDTH).step_by(7) {
                if !inside(&e, x, y) && !inside(&w, x, y) {
                    assert_eq!(fb.get(x, y), Ink::Green);
                }
            }
        }
    }

    fn header_count(fb: &FrameBuffer, ink: Ink) -> usize {
        let r = events_rect();
        let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
        (2..RULE_Y as u32)
            .flat_map(|dy| (2..r.size.width - 2).map(move |dx| (dx, dy)))
            .filter(|&(dx, dy)| fb.get(x0 + dx, y0 + dy) == ink)
            .count()
    }

    #[test]
    fn tomorrows_events_say_tomorrow_in_blue() {
        let ev = events(2);
        let ev = refs(&ev);
        let draw = |tomorrow| {
            let mut fb = FrameBuffer::new(Ink::Green);
            let info = EventsInfo { date: "Wed 25 Nov", status: "x", events: Some(&ev), tomorrow, sun: None };
            draw_events_box(&mut fb, &info, Backdrop::Solid);
            fb
        };
        let (today, tomorrow) = (draw(false), draw(true));
        assert_ne!(today.as_bytes(), tomorrow.as_bytes());
        assert!(header_count(&tomorrow, Ink::Blue) > 20, "'Tomorrow' is blue");
        assert_eq!(header_count(&today, Ink::Blue), 0);
    }

    #[test]
    fn battery_sits_in_the_top_right_corner() {
        // blue: an ink the icon does not use
        let draw = |pct| {
            let mut fb = FrameBuffer::new(Ink::Blue);
            draw_battery(&mut fb, pct, None);
            fb
        };
        let r = battery_rect();
        assert!(WIDTH as i32 - r.bottom_right().unwrap().x < 12 && r.top_left.y < 20 && r.size.height < 30, "{r:?}");
        let count =
            |fb: &FrameBuffer, ink| (0..HEIGHT).flat_map(|y| (0..WIDTH).map(move |x| (x, y))).filter(|&(x, y)| fb.get(x, y) == ink).count();
        let drawn = |fb: &FrameBuffer| WIDTH as usize * HEIGHT as usize - count(fb, Ink::Blue);
        for pct in [0, 9, 87, 100] {
            let fb = draw(pct);
            assert!(count(&fb, Ink::Black) > 0 && count(&fb, Ink::White) > 0, "black on a white plate");
            // only the icon (47x16) on its plate (49x18): nothing cut off
            assert_eq!(drawn(&fb), 49 * 18, "{pct}%");
            assert!((0..HEIGHT).all(|y| (0..WIDTH).all(|x| inside(&r, x, y) || fb.get(x, y) == Ink::Blue)));
        }
        assert_ne!(draw(87).as_bytes(), draw(30).as_bytes(), "battery level");
        // the days left over the fill, once known
        let with_days = |pct, days| {
            let mut fb = FrameBuffer::new(Ink::Blue);
            draw_battery(&mut fb, pct, Some(days));
            fb
        };
        // black inside the body (not its outline): the days, or "--" until they are known
        let inner = |fb: &FrameBuffer| {
            let p = r.top_left + Point::new(2, 2);
            (p.y + 1..p.y + BATTERY_BODY.1 - 1)
                .flat_map(|y| (p.x + 1..p.x + BATTERY_BODY.0 - 1).map(move |x| (x, y)))
                .filter(|&(x, y)| fb.get(x as u32, y as u32) == Ink::Black)
                .count()
        };
        assert!(inner(&draw(60)) > 4, "-- while the days are not known yet");
        assert!(inner(&with_days(60, 27)) > inner(&draw(60)) + 20, "digits in black");
        assert_ne!(with_days(60, 27).as_bytes(), with_days(60, 28).as_bytes());
        assert_eq!(drawn(&with_days(100, 999)), 49 * 18, "999d fits");
        // the most days' label inside the outline, a pixel clear of it each side
        let widest = text_width(&BATTERY_FONT, &format!("{}d", crate::battery::MAX_DAYS));
        assert!(widest <= BATTERY_BODY.0 - 4, "{widest} px");
        assert!(count(&draw(10), Ink::Red) > 3, "low battery is red");
        assert_eq!(count(&draw(90), Ink::Red), 0);
        // the tip, right of the body: green only when full
        let tip = |fb: &FrameBuffer| fb.get((r.top_left.x + 2 + BATTERY_BODY.0 + 1) as u32, (r.top_left.y + 10) as u32);
        assert_eq!(tip(&draw(100)), Ink::Green, "full: the tip green too");
        assert_eq!(tip(&draw(99)), Ink::Black);
    }

    #[test]
    fn the_battery_warning_takes_the_boxes_place_and_fits() {
        let r = low_battery_rect();
        let (e, w) = (events_rect(), weather_rect());
        assert_eq!((r.top_left, r.bottom_right()), (e.top_left, w.bottom_right()));
        assert!(r.size.width * r.size.height * 5 < WIDTH * HEIGHT, "under 20 % of the screen");
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_low_battery(&mut fb);
        untouched_outside(&fb, &r);
        let count = |ink| (0..HEIGHT).flat_map(|y| (0..WIDTH).map(move |x| (x, y))).filter(|&(x, y)| fb.get(x, y) == ink).count();
        assert!(count(Ink::Red) > 300 && count(Ink::Black) > 300, "red battery and title, black line");
        let text = text_width(&SMALL_FONT, "Photos, weather and calendar update again once it is charged");
        assert!(64 + 6 + 24 + text + 2 * PAD < r.size.width as i32, "the text fits beside the icon");
    }

    #[test]
    fn the_photo_date_leaves_the_corner_to_the_battery() {
        let half = (WIDTH - crate::screen::GAP) / 2;
        let full = Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT));
        let right = Rectangle::new(Point::new((WIDTH - half) as i32, 0), Size::new(half, HEIGHT));
        let left = Rectangle::new(Point::zero(), Size::new(half, HEIGHT));
        let b = battery_rect();
        for area in [full, right] {
            let d = photo_date_rect(&area);
            assert!(d.bottom_right().unwrap().x < b.top_left.x, "{d:?} left of {b:?}");
        }
        // the left photo's date stays in its corner
        assert_eq!(photo_date_rect(&left).bottom_right().unwrap().x, half as i32 - MARGIN as i32 - 1);
    }

    fn icon_fb(icon: Icon, night: Option<f32>) -> FrameBuffer {
        let mut fb = FrameBuffer::new(Ink::Green);
        draw_icon(&mut fb, icon, Point::new(100, 100), night);
        fb
    }

    fn count(fb: &FrameBuffer, ink: Ink) -> usize {
        (70..130).flat_map(|y| (70..130).map(move |x| (x, y))).filter(|&(x, y)| fb.get(x, y) == ink).count()
    }

    fn icon_inks(icon: Icon, night: Option<f32>) -> (usize, usize, usize) {
        let fb = icon_fb(icon, night);
        (count(&fb, Ink::Yellow), count(&fb, Ink::Red), count(&fb, Ink::Black))
    }

    #[test]
    fn a_thunderstorm_has_a_big_lightning_bolt() {
        let (yellow, _, _) = icon_inks(Icon::Thunder, None);
        assert!(yellow >= 40, "{yellow} yellow pixels: the bolt must be seen, not just the cloud");
        let (yellow, _, _) = icon_inks(Icon::Thunder, Some(0.5));
        assert!(yellow >= 40, "at night too: {yellow}");
    }

    #[test]
    fn night_hours_have_a_black_sky_tile() {
        let square = (ICON_SIZE * ICON_SIZE) as usize;
        for icon in [Icon::Clear, Icon::PartlyCloudy, Icon::Cloudy, Icon::Rain, Icon::Fog, Icon::Snow, Icon::Thunder] {
            let fb = icon_fb(icon, Some(0.3));
            assert_eq!(count(&fb, Ink::Green), 60 * 60 - square, "{icon:?}: the tile covers the whole icon square");
            assert!(count(&fb, Ink::Black) > square / 4, "{icon:?}: black sky");
        }
        assert_eq!(count(&icon_fb(Icon::Clear, None), Ink::Black), 0, "no tile by day");
    }

    #[test]
    fn clear_night_sky_has_stars() {
        assert!(count(&icon_fb(Icon::Clear, Some(0.5)), Ink::White) >= 4, "stars");
        assert!(count(&icon_fb(Icon::Fog, Some(0.5)), Ink::White) > 20, "fog lines turn white at night");
    }

    #[test]
    fn clear_night_shows_the_moon_not_the_sun() {
        let (_, red_day, _) = icon_inks(Icon::Clear, None);
        assert!(red_day > 10, "the sun has red rays");
        let (yellow, red, _) = icon_inks(Icon::Clear, Some(0.5));
        assert_eq!(red, 0, "no sun rays at night");
        assert!(yellow > 100, "full moon");
        let (_, red, _) = icon_inks(Icon::PartlyCloudy, Some(0.5));
        assert_eq!(red, 0, "partly cloudy night: moon behind the cloud");
    }

    #[test]
    fn moon_shows_its_phase() {
        let lit = |p| icon_inks(Icon::Clear, Some(p)).0;
        assert!(lit(0.5) > lit(0.25) + 50, "full > first quarter");
        assert!(lit(0.25) > lit(0.05) + 50, "first quarter > thin crescent");
        let fb = icon_fb(Icon::Clear, Some(0.0));
        assert!(count(&fb, Ink::Yellow) < 10 && count(&fb, Ink::Blue) > 10, "new moon: dark, its disc outlined");
        assert!((lit(0.25) as i32 - lit(0.75) as i32).abs() < 20, "first and last quarter equally lit");
    }

    #[test]
    fn header_shows_sunrise_and_sunset() {
        let draw = |sun| {
            let mut fb = FrameBuffer::new(Ink::Green);
            let info = EventsInfo { date: "Wed 25 Nov", status: "Tel Aviv", events: Some(&[]), tomorrow: false, sun };
            draw_events_box(&mut fb, &info, Backdrop::Solid);
            fb
        };
        let with = draw(Some(((6, 21), (16, 38))));
        assert_ne!(with.as_bytes(), draw(None).as_bytes());
        assert!(header_count(&with, Ink::Yellow) > 5, "small sun glyphs");
        assert_ne!(with.as_bytes(), draw(Some(((7, 1), (17, 2)))).as_bytes(), "times are drawn");
    }

    #[test]
    fn the_first_column_shows_the_time_and_the_outdoor_temperature() {
        let s = slots(14.0);
        let draw = |temps, time| {
            let mut fb = FrameBuffer::new(Ink::Green);
            draw_weather_box(&mut fb, Some(s.iter()), temps, time, Backdrop::Solid);
            fb
        };
        let plain = draw(None, None);
        let r = weather_rect();
        for fb in [draw(Some(-10.0), Some((23, 59))), draw(Some(16.0), Some((9, 5)))] {
            untouched_outside(&fb, &r);
            assert_ne!(fb.as_bytes(), plain.as_bytes());
        }
        assert_ne!(draw(Some(16.0), None).as_bytes(), draw(Some(17.0), None).as_bytes(), "outdoor");
        assert_ne!(draw(None, Some((21, 30))).as_bytes(), draw(None, Some((21, 31))).as_bytes(), "the time");
        // the icons evenly apart, the last column inside the box
        let last = FIRST_CX + 2 * COL_STEP;
        assert!(last + text_width(&TEMP_FONT, "-10°") / 2 + 2 <= WEATHER_W as i32 && last + ICON_SIZE as i32 / 2 < WEATHER_W as i32);
        assert!(FIRST_CX - text_width(&TEMP_FONT, "-10°") / 2 > 0, "the first column inside the box");
    }

    #[test]
    fn every_icon_draws_inside_its_square() {
        let c = Point::new(100, 100);
        let half = (ICON_SIZE / 2) as i32;
        let square = Rectangle::new(c - Point::new(half, half), Size::new(ICON_SIZE, ICON_SIZE));
        for icon in
            [Icon::Clear, Icon::PartlyCloudy, Icon::Cloudy, Icon::Fog, Icon::Drizzle, Icon::Rain, Icon::Showers, Icon::Thunder, Icon::Snow]
        {
            let mut fb = FrameBuffer::new(Ink::White);
            draw_icon(&mut fb, icon, c, None);
            let mut drawn = 0;
            for y in 0..200 {
                for x in 0..200 {
                    if fb.get(x, y) != Ink::White {
                        assert!(inside(&square, x, y), "{icon:?} drew outside its square at ({x},{y})");
                        drawn += 1;
                    }
                }
            }
            assert!(drawn > 20, "{icon:?} drew almost nothing");
        }
    }
}
