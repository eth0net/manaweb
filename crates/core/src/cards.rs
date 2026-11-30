//! The Scryfall card cache: one full replace per bulk file, plus the lookups
//! v0 needs.
//!
//! Two tables rather than one, for the reasons in `docs/scryfall.md`.

use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use manaweb_scryfall::{BulkData, Card, CardStream, Color, Error as ScryfallError};
use sqlx::{Sqlite, SqlitePool, Transaction};

use crate::{Error, Result};

/// What one replace did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Printings written.
    pub written: i64,
    /// Distinct cards those printings belong to.
    pub cards: i64,
    /// Records the cache didn't take, either unparsable or refused by the
    /// schema. Skipped rather than fatal, so one odd record doesn't cost a
    /// week's refresh; too many of them refuse the whole sync instead.
    pub skipped: i64,
}

/// One attempt, success or refusal, as `sync_history` records it.
#[derive(Debug, Default)]
struct Attempt {
    report: SyncReport,
    /// Printings the cache held going in, read before the deletes.
    held: Option<i64>,
}

/// The `updated_at` of the last file ingested for `kind`, if any.
///
/// A cache left behind by a migration answers `None`, which is what makes a
/// refresh re-sync it and an export refuse it.
///
/// # Errors
///
/// Fails on a database error.
pub async fn last_synced(pool: &SqlitePool, kind: &str) -> Result<Option<String>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT updated_at FROM bulk_sync WHERE kind = ? AND schema_version = ?")
            .bind(kind)
            .bind(crate::db::schema())
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(updated_at,)| updated_at))
}

/// How many printings the last file for `kind` held.
///
/// Any schema version, unlike [`last_synced`]: a migration since says nothing
/// about how big Scryfall's catalog was.
async fn synced_count(pool: &SqlitePool, kind: &str) -> Result<Option<i64>> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT card_count FROM bulk_sync WHERE kind = ?")
        .bind(kind)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(count,)| count))
}

/// How much of a file may be unreadable before it is not the file it says it
/// is. A tripwire rather than a calibration: a parser that stopped reading a
/// field it used to read loses most of a file, not a hundredth of one.
const ALLOWED_SKIPS: f64 = 0.01;

/// Below this many records that share is noise, so the count stands on its
/// own instead. A file that short is what [`LEAST_KEPT`] refuses.
const ENOUGH_READ: i64 = 1_000;

/// How far a catalog may shrink against the last one and still be published.
/// Printings do leave — 142 of them one week in September 2026 — but not in
/// thousands, so a drop like that is Scryfall doing something else.
const LEAST_KEPT: f64 = 0.95;

/// Fields a record can lose without failing to parse, because each is
/// `Option` or defaulted: every row still reads, nothing is skipped, and the
/// column ships empty. Counted, and refused at zero — `docs/scryfall.md`
/// carries why that bound wants no calibration, and why `oracle_id` is not
/// among them.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Shape {
    cmc: i64,
    finishes: i64,
    games: i64,
    legalities: i64,
    type_line: i64,
}

impl Shape {
    /// Counted off the record rather than off what the cache kept, which is
    /// the difference between asking about Scryfall and asking about us.
    fn see(&mut self, card: &Card) {
        self.cmc += i64::from(card.cmc.is_some());
        self.finishes += i64::from(!card.finishes.is_empty());
        self.games += i64::from(!card.games.is_empty());
        self.legalities += i64::from(!card.legalities.is_empty());
        self.type_line += i64::from(card.type_line.is_some());
    }

    /// Every field nothing in the file carried, so a file restructured rather
    /// than renamed costs one refusal and not one per field.
    fn missing(self) -> Vec<&'static str> {
        [
            ("cmc", self.cmc),
            ("finishes", self.finishes),
            ("games", self.games),
            ("legalities", self.legalities),
            ("type_line", self.type_line),
        ]
        .into_iter()
        .filter_map(|(field, seen)| (seen == 0).then_some(field))
        .collect()
    }
}

/// Replaces the entire cache from `cards`, in one transaction.
///
/// Readers stay on the previous catalog until it commits, and a failure part
/// way leaves that catalog intact.
///
/// # Errors
///
/// Fails on a database error, an unreadable stream, a stream that yielded no
/// cards at all, one that lost too many of them on the way in, one no record
/// of which carried a field the cache reads, or one holding far fewer
/// printings than the last. Each of those would otherwise publish a
/// catalog nobody looked at. A single row the schema refuses is counted, not
/// raised, and a history row that would not write is logged rather than
/// raised: it is bookkeeping about the sync, not part of it.
pub async fn replace(
    pool: &SqlitePool,
    bulk: &BulkData,
    cards: &mut CardStream,
) -> Result<SyncReport> {
    let mut attempt = Attempt::default();
    let synced = ingest(pool, bulk, cards, &mut attempt).await;
    // On the pool rather than in the transaction `ingest` rolls back, because a
    // refused sync leaving no trace is the one worth being able to read.
    if let Err(error) = note(pool, bulk, &attempt, synced.as_ref().err()).await {
        // Bookkeeping about the work, so it cannot fail the work. Logged
        // because nothing else would ever say the row went missing.
        tracing::warn!("no sync history row: {error}");
    }
    synced.map(|()| attempt.report)
}

/// Which guard refused, short enough to count a history by.
fn outcome(error: &Error) -> &'static str {
    match error {
        Error::EmptySync => "empty",
        Error::SkippedSync { .. } => "skipped",
        Error::ShrunkSync { .. } => "shrunk",
        Error::ShapeSync { .. } => "shape",
        Error::Scryfall(_) => "stream",
        Error::Sqlx(_) => "database",
        _ => "error",
    }
}

async fn note(
    pool: &SqlitePool,
    bulk: &BulkData,
    attempt: &Attempt,
    refused: Option<&Error>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO sync_history
             (kind, updated_at, outcome, written, cards, skipped, held)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&bulk.kind)
    .bind(&bulk.updated_at)
    .bind(refused.map_or("synced", outcome))
    .bind(attempt.report.written)
    .bind(attempt.report.cards)
    .bind(attempt.report.skipped)
    .bind(attempt.held)
    .execute(pool)
    .await?;
    Ok(())
}

/// How many attempts this file has already cost, whatever each came to.
///
/// # Errors
///
/// Fails on a database error.
pub async fn attempts(pool: &SqlitePool, kind: &str, updated_at: &str) -> Result<i64> {
    let (count,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM sync_history WHERE kind = ? AND updated_at = ?")
            .bind(kind)
            .bind(updated_at)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// The replace itself, leaving its caller to record what it came to.
async fn ingest(
    pool: &SqlitePool,
    bulk: &BulkData,
    cards: &mut CardStream,
    attempt: &mut Attempt,
) -> Result<()> {
    // Before the deletes, which is the last moment the previous catalog's own
    // size can be read.
    let before = synced_count(pool, &bulk.kind).await?;
    attempt.held = before;
    let mut tx = pool.begin().await?;
    let report = &mut attempt.report;
    let mut shape = Shape::default();
    let mut legalities = HashMap::new();
    let mut oracles: HashMap<String, Oracle> = HashMap::new();

    // Printings are written before their oracle rows exist, since printings
    // are what decide a card's representative one.
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *tx)
        .await?;
    // Both resolve against the printings below and cascade from them, so
    // leaving them here would publish products and sheets holding nothing.
    crate::boosters::clear(&mut tx).await?;
    crate::products::clear(&mut tx).await?;
    for statement in [
        "DELETE FROM card_search",
        "DELETE FROM cards",
        "DELETE FROM oracle",
        "DELETE FROM legalities",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }

    loop {
        match cards.try_next().await {
            Ok(None) => break,
            Ok(Some(card)) => {
                shape.see(&card);
                let legalities_id = intern_legalities(&mut tx, &mut legalities, &card).await?;
                match insert_printing(&mut tx, &card, legalities_id).await {
                    Ok(()) => {
                        Oracle::absorb(&mut oracles, &card);
                        report.written += 1;
                    }
                    // A printing the schema has no room for: two sharing a
                    // set, number and language, or one whose faces name no
                    // oracle between them.
                    Err(Error::Sqlx(error)) if refused_one_row(&error) => report.skipped += 1,
                    Err(error) => return Err(error),
                }
            }
            // One unparsable line shouldn't cost the whole refresh.
            Err(ScryfallError::Parse { .. }) => report.skipped += 1,
            Err(other) => return Err(other.into()),
        }
    }

    // Before the guards below, so a refused attempt is recorded with the count
    // it read rather than with a zero that contradicts its own `written`.
    report.cards = i64::try_from(oracles.len()).unwrap_or(i64::MAX);

    // Dropping the transaction rolls back the deletes, so each of these
    // leaves the catalog that is published where it was.
    if report.written == 0 {
        return Err(Error::EmptySync);
    }
    let read = report.written + report.skipped;
    #[expect(
        clippy::cast_precision_loss,
        reason = "a file of 2^53 records is not the one being read"
    )]
    if read >= ENOUGH_READ && report.skipped as f64 > read as f64 * ALLOWED_SKIPS {
        return Err(Error::SkippedSync {
            skipped: report.skipped,
            read,
        });
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "a catalog of 2^53 printings is not this one"
    )]
    if let Some(before) = before
        && (report.written as f64) < before as f64 * LEAST_KEPT
    {
        return Err(Error::ShrunkSync {
            written: report.written,
            before,
            what: "printings",
        });
    }

    let missing = shape.missing();
    if !missing.is_empty() {
        return Err(Error::ShapeSync {
            fields: missing.join(", "),
        });
    }

    for (id, oracle) in &oracles {
        oracle.insert(&mut tx, id).await?;
    }

    sqlx::query(
        "INSERT INTO bulk_sync (kind, updated_at, card_count, schema_version)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(kind) DO UPDATE SET
             updated_at     = excluded.updated_at,
             card_count     = excluded.card_count,
             schema_version = excluded.schema_version,
             synced_at      = datetime('now')",
    )
    .bind(&bulk.kind)
    .bind(&bulk.updated_at)
    .bind(report.written)
    .bind(crate::db::schema())
    .execute(&mut *tx)
    .await?;

    crate::catalog::order(&mut tx).await?;

    tx.commit().await?;

    // The replace writes the whole catalog, so the WAL is about as large as
    // the database until it's checkpointed. Small VPS, so reclaim it now.
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await?;

    Ok(())
}

/// A card under construction, accumulated across its printings.
///
/// Fields come from the best-ranked printing, then anything still missing from
/// whichever printing has it — which is what fills in reversible printings.
#[derive(Debug)]
struct Oracle {
    rank: Rank,
    name: String,
    type_line: Option<String>,
    mana_cost: Option<String>,
    cmc: Option<f64>,
    text: Option<String>,
    colors: Option<String>,
    color_identity: String,
    power: Option<String>,
    toughness: Option<String>,
    loyalty: Option<String>,
    defense: Option<String>,
    keywords: String,
    reserved: bool,
    edhrec_rank: Option<i64>,
    game_changer: Option<bool>,
    kind: i64,
    paper: bool,
    printings: i64,
    default_print: String,
    printed_names: BTreeSet<String>,
}

/// Orders printings so the one a person means comes first: paper over digital,
/// a set someone drafted over a boutique release, a card over the novelty
/// printed back to back with itself, newest, one that can be had unfoiled,
/// lowest number, then the id so nothing is left to the file's order.
///
/// Compared field by field in the order declared, so the declaration is the
/// order, and `catalog::ORDER` repeats it in SQL.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "sort keys read off one card, not state carried between calls"
)]
struct Rank {
    digital: bool,
    boutique: bool,
    unboostered: bool,
    folded: bool,
    age: Reverse<String>,
    foil_only: bool,
    collector_number: String,
    id: String,
}

fn rank(card: &Card) -> Rank {
    Rank {
        digital: card.digital,
        boutique: !matches!(card.set_type.as_str(), "expansion" | "core"),
        unboostered: !card.booster,
        folded: card.layout == "reversible_card",
        age: Reverse(card.released_at.clone()),
        foil_only: !card.finishes.iter().any(|finish| finish == "nonfoil"),
        collector_number: card.collector_number.clone(),
        id: card.id.to_string(),
    }
}

/// 0 card, 1 token or emblem, 2 art series. Search ranks in that order.
fn kind(card: &Card) -> i64 {
    match card.layout.as_str() {
        "token" | "double_faced_token" | "emblem" => 1,
        "art_series" => 2,
        _ => 0,
    }
}

impl Oracle {
    fn from(card: &Card) -> Self {
        Self {
            rank: rank(card),
            name: card.name.clone(),
            type_line: card.type_line.clone(),
            mana_cost: card.mana_cost.clone(),
            cmc: card.cmc.map(f64::from),
            text: card.oracle_text.clone(),
            colors: card.colors.as_deref().map(canonical_colors),
            color_identity: canonical_colors(&card.color_identity),
            power: card.power.clone(),
            toughness: card.toughness.clone(),
            loyalty: card.loyalty.clone(),
            defense: card.defense.clone(),
            keywords: json(&card.keywords),
            reserved: card.reserved,
            edhrec_rank: card.edhrec_rank.map(i64::from),
            game_changer: card.game_changer,
            kind: kind(card),
            paper: !card.digital,
            // Paper only: the count is what a collector could own, and search
            // never returns a card that exists nowhere but Arena.
            printings: i64::from(!card.digital),
            default_print: card.id.to_string(),
            printed_names: card.printed_name.clone().into_iter().collect(),
        }
    }

    fn absorb(oracles: &mut HashMap<String, Self>, card: &Card) {
        // The lifted id, not `card.oracle_id`: a reversible printing has none
        // at the top level, and must still land under the card it depicts.
        let Some(id) = oracle_id(card) else {
            return;
        };
        let incoming = Self::from(card);

        match oracles.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(incoming);
            }
            // Whichever ranks better keeps its own fields and folds the
            // other in.
            Entry::Occupied(slot) => {
                let entry = slot.into_mut();
                if incoming.rank < entry.rank {
                    let displaced = std::mem::replace(entry, incoming);
                    entry.merge(displaced);
                } else {
                    entry.merge(incoming);
                }
            }
        }
    }

    /// Folds in a printing this one outranks: counts add, and anything missing
    /// here comes from there.
    fn merge(&mut self, other: Self) {
        self.printings += other.printings;
        self.printed_names.extend(other.printed_names);
        self.kind = self.kind.min(other.kind);
        self.paper |= other.paper;

        fill(&mut self.type_line, other.type_line);
        fill(&mut self.mana_cost, other.mana_cost);
        fill(&mut self.cmc, other.cmc);
        fill(&mut self.text, other.text);
        fill(&mut self.colors, other.colors);
        fill(&mut self.power, other.power);
        fill(&mut self.toughness, other.toughness);
        fill(&mut self.loyalty, other.loyalty);
        fill(&mut self.defense, other.defense);
    }

    async fn insert(&self, tx: &mut Transaction<'_, Sqlite>, id: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO oracle (
                id, name, type_line, mana_cost, cmc, oracle_text, colors,
                color_identity, power, toughness, loyalty, defense, keywords,
                reserved, edhrec_rank, game_changer, kind, paper, printings,
                default_print
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&self.name)
        .bind(&self.type_line)
        .bind(&self.mana_cost)
        .bind(self.cmc)
        .bind(&self.text)
        .bind(&self.colors)
        .bind(&self.color_identity)
        .bind(&self.power)
        .bind(&self.toughness)
        .bind(&self.loyalty)
        .bind(&self.defense)
        .bind(&self.keywords)
        .bind(self.reserved)
        .bind(self.edhrec_rank)
        .bind(self.game_changer)
        .bind(self.kind)
        .bind(self.paper)
        .bind(self.printings)
        .bind(&self.default_print)
        .execute(&mut **tx)
        .await?;

        sqlx::query("INSERT INTO card_search (name, printed_names, oracle_id) VALUES (?, ?, ?)")
            .bind(&self.name)
            .bind(
                self.printed_names
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
            )
            .bind(id)
            .execute(&mut **tx)
            .await?;

        Ok(())
    }
}

fn fill<T>(slot: &mut Option<T>, from: Option<T>) {
    if slot.is_none() {
        *slot = from;
    }
}

/// Stores each distinct legality combination once and hands back its id.
async fn intern_legalities(
    tx: &mut Transaction<'_, Sqlite>,
    seen: &mut HashMap<String, i64>,
    card: &Card,
) -> Result<i64> {
    let encoded = json(&card.legalities);
    if let Some(id) = seen.get(&encoded) {
        return Ok(*id);
    }

    let (id,): (i64,) = sqlx::query_as("INSERT INTO legalities (json) VALUES (?) RETURNING id")
        .bind(&encoded)
        .fetch_one(&mut **tx)
        .await?;
    seen.insert(encoded, id);
    Ok(id)
}

async fn insert_printing(
    tx: &mut Transaction<'_, Sqlite>,
    card: &Card,
    legalities_id: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO cards (
            id, oracle_id, printed_name, lang, released_at, layout,
            set_code, set_name, set_type, collector_number, rarity,
            legalities_id, games, finishes,
            digital, promo, reprint, variation, oversized, booster, full_art,
            textless, border_color, frame, artist, illustration_id,
            flavor_text, image_status, card_faces
        ) VALUES (
            ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?,
            ?, ?, ?,
            ?, ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?,
            ?, ?, ?
        )",
    )
    .bind(card.id.to_string())
    .bind(oracle_id(card))
    .bind(&card.printed_name)
    .bind(&card.lang)
    .bind(&card.released_at)
    .bind(&card.layout)
    .bind(&card.set_code)
    .bind(&card.set_name)
    .bind(&card.set_type)
    .bind(&card.collector_number)
    .bind(&card.rarity)
    .bind(legalities_id)
    .bind(json(&card.games))
    .bind(json(&card.finishes))
    .bind(card.digital)
    .bind(card.promo)
    .bind(card.reprint)
    .bind(card.variation)
    .bind(card.oversized)
    .bind(card.booster)
    .bind(card.full_art)
    .bind(card.textless)
    .bind(&card.border_color)
    .bind(&card.frame)
    .bind(&card.artist)
    .bind(illustration_id(card))
    .bind(&card.flavor_text)
    .bind(&card.image_status)
    .bind(card.card_faces.as_ref().map(|faces| faces.get().to_owned()))
    .execute(&mut **tx)
    .await?;

    Ok(())
}

/// SQLite's constraint failures, which share a low byte and leave the
/// transaction usable where a disk or protocol error would not.
const CONSTRAINT: i32 = 19;

/// Whether the database refused one row rather than giving up.
fn refused_one_row(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(refused) = error else {
        return false;
    };
    refused
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(|code| code & 0xff == CONSTRAINT)
}

/// What the cache lifts off a face where the top level omits it. Serde fills
/// only what it finds, so each reader takes the one field it came for.
#[derive(serde::Deserialize)]
struct Face {
    oracle_id: Option<String>,
    illustration_id: Option<String>,
}

/// Scryfall omits the top-level `oracle_id` on `reversible_card` printings, but
/// both faces carry it and across every one of them they agree. Lift it, or a
/// card you own can't be referenced by a deck: design entries key on
/// `oracle_id`.
fn oracle_id(card: &Card) -> Option<String> {
    if let Some(id) = card.oracle_id {
        return Some(id.to_string());
    }

    let faces: Vec<Face> = serde_json::from_str(card.card_faces.as_ref()?.get()).ok()?;
    faces.into_iter().find_map(|face| face.oracle_id)
}

/// A two-faced printing carries its artwork per face and nothing at the top,
/// so the front's is the one a scanner reads off the card in hand.
fn illustration_id(card: &Card) -> Option<String> {
    if let Some(id) = card.illustration_id {
        return Some(id.to_string());
    }

    let faces: Vec<Face> = serde_json::from_str(card.card_faces.as_ref()?.get()).ok()?;
    faces.into_iter().next()?.illustration_id
}

/// WUBRG order, so a color identity compares as a string. `Color` is declared
/// in that order, so sorting is enough.
fn canonical_colors(colors: &[Color]) -> String {
    let mut sorted = colors.to_vec();
    sorted.sort_unstable();
    sorted.iter().map(|color| color.as_str()).collect()
}

fn json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("card fields are plain data")
}

/// Printings in the cache.
///
/// # Errors
///
/// Fails on a database error.
pub async fn count(pool: &SqlitePool) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM cards")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

/// The print a CSV row identifies. Unique across Default Cards, so at most one.
///
/// # Errors
///
/// Fails on a database error.
pub async fn printing_id(
    pool: &SqlitePool,
    set_code: &str,
    collector_number: &str,
    lang: &str,
) -> Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM cards
         WHERE set_code = ? AND collector_number = ? AND lang = ?",
    )
    .bind(set_code)
    .bind(collector_number)
    .bind(lang)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// Enough of a card to render a search result.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CardBrief {
    pub oracle_id: String,
    pub name: String,
    pub type_line: Option<String>,
    /// Printings of this card, so a grouped result needn't count them again.
    pub printings: i64,
    pub print_id: String,
    pub set_code: String,
    pub collector_number: String,
    pub lang: String,
    pub layout: String,
    pub image_status: String,
}

/// What a search should surface.
///
/// Digital-only cards are never returned: they can't be owned on paper.
#[derive(Debug, Clone, Copy)]
pub struct Search {
    /// One row per card rather than per printing.
    pub group_printings: bool,
    pub tokens: bool,
    pub art_series: bool,
    pub limit: u32,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            group_printings: true,
            tokens: true,
            art_series: true,
            limit: 20,
        }
    }
}

/// One row per card, showing its representative printing.
const GROUPED: &str = "\
    SELECT o.id AS oracle_id, o.name, o.type_line, o.printings,
           c.id AS print_id, c.set_code, c.collector_number, c.lang,
           c.layout, c.image_status
    FROM card_search s
    JOIN oracle o ON o.id = s.oracle_id
    JOIN cards c ON c.id = o.default_print
    WHERE card_search MATCH ?1 AND o.paper
      AND (o.kind <> 1 OR ?3) AND (o.kind <> 2 OR ?4)
    ORDER BY CASE WHEN lower(o.name) = lower(?2) THEN 0 ELSE 1 END,
             o.kind, bm25(card_search)
    LIMIT ?5";

/// Every printing, in the order `seq` holds, which is the one that picked the
/// representative.
const UNGROUPED: &str = "\
    SELECT o.id AS oracle_id, o.name, o.type_line, o.printings,
           c.id AS print_id, c.set_code, c.collector_number, c.lang,
           c.layout, c.image_status
    FROM card_search s
    JOIN oracle o ON o.id = s.oracle_id
    JOIN cards c ON c.oracle_id = o.id
    WHERE card_search MATCH ?1 AND o.paper AND NOT c.digital
      AND (o.kind <> 1 OR ?3) AND (o.kind <> 2 OR ?4)
    ORDER BY CASE WHEN lower(o.name) = lower(?2) THEN 0 ELSE 1 END,
             o.kind, bm25(card_search), c.seq
    LIMIT ?5";

/// Name search, for a client that hasn't cached the catalog yet.
///
/// Ranks cards above tokens above art series, with an exact name match above
/// all three.
///
/// # Errors
///
/// Fails on a database error.
pub async fn search(pool: &SqlitePool, query: &str, opts: Search) -> Result<Vec<CardBrief>> {
    let Some(fts) = fts_query(query) else {
        return Ok(Vec::new());
    };

    Ok(sqlx::query_as(if opts.group_printings {
        GROUPED
    } else {
        UNGROUPED
    })
    .bind(fts)
    .bind(query.trim())
    .bind(opts.tokens)
    .bind(opts.art_series)
    .bind(opts.limit)
    .fetch_all(pool)
    .await?)
}

/// Quotes each word and makes it a prefix, so user input can't be FTS5 syntax.
/// `None` when there's nothing to search for.
fn fts_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| format!("\"{}\"*", term.replace('"', "\"\"")))
        .collect();

    (!terms.is_empty()).then(|| terms.join(" "))
}
