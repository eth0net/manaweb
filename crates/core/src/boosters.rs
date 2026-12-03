//! The booster cache: what a pack can draw from, out of MTGJSON.
//!
//! One full replace per build, like the card cache, and resolved against it:
//! a sheet names cards by MTGJSON's uuid and this is where that stops being
//! true. Reasoning and figures are in `docs/products.md`.

use std::collections::HashMap;

use manaweb_mtgjson::{Identity, Pull, Rows, Sheet, Slot, Variant};
use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use crate::sync::Arm;
use crate::{Error, Result};

/// A sheet's own key, which is a set's and a configuration's before it is a
/// name: `blb`'s `common` sheet is not `mh3`'s.
type Sheets = HashMap<(String, String, String), i64>;

/// A set code as the card cache spells it, MTGJSON spelling it two ways —
/// `docs/products.md`. Sheet names keep their own case, being camelCase.
fn code(set_code: &str) -> String {
    set_code.to_lowercase()
}

/// How much of the last sheet count a new one has to keep.
const LEAST_KEPT: f64 = 0.95;

/// What the cache held before a replace, each count weighed against the one
/// this sync wrote. A sheet count alone says nothing about a file truncated
/// below it: the sheets arrive whole and the rows they draw on do not.
#[derive(Debug, Clone, Copy)]
struct Held {
    sheets: i64,
    slots: i64,
    pool: i64,
}

/// What one replace did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    pub sheets: i64,
    pub variants: i64,
    /// Slot rows, and those naming a sheet this build does not carry.
    pub slots: Arm,
    /// Cards placed on sheets, and those reaching no printing at all: a uuid
    /// the identifier tables do not carry, or one the cache has never held.
    pub pool: Arm,
    /// Of those placed, the ones the cache exports no position for. Every card
    /// of a digital configuration is one, which is the whole of sixteen.
    pub digital: i64,
}

/// The five tables one sync reads, opened by the caller so tests can hand it
/// fixtures and the refresh can hand it downloads.
///
/// `tokenIdentifiers` is not among them: no card on any sheet is keyed there,
/// so a booster resolves whole without it. A decklist's `tokens` board does
/// not — see `docs/products.md`.
#[derive(Debug)]
pub struct Tables {
    /// Read first and held only for the length of the sync.
    pub identities: Rows<Identity>,
    pub sheets: Rows<Sheet>,
    pub variants: Rows<Variant>,
    pub slots: Rows<Slot>,
    pub pool: Rows<Pull>,
}

/// Replaces the booster cache from one MTGJSON build.
///
/// Refuses rather than publishes a half-filled one: the transaction rolls
/// back, leaving whatever the last good sync wrote.
///
/// # Errors
///
/// Fails on a database or stream error, and refuses a build that reads empty,
/// that names printings the cache has never held, or that holds markedly
/// fewer sheets than the last.
pub async fn replace(pool: &SqlitePool, tables: Tables) -> Result<Report> {
    let Tables {
        mut identities,
        mut sheets,
        mut variants,
        mut slots,
        pool: mut pulls,
    } = tables;

    let printing = identify(&mut identities).await?;
    let before = count(pool).await?;
    let mut tx = pool.begin().await?;
    let mut report = Report::default();

    clear(&mut tx).await?;

    let ids = write_sheets(&mut tx, &mut sheets, &mut report).await?;
    write_variants(&mut tx, &mut variants, &mut report).await?;
    write_slots(&mut tx, &mut slots, &ids, &mut report).await?;
    write_pool(&mut tx, &mut pulls, &ids, &printing, &mut report).await?;

    refuse(&report, before)?;
    report.digital = digital(&mut tx).await?;
    tx.commit().await?;
    Ok(report)
}

/// Every booster row, which the card sync takes out too rather than leave a
/// sheet standing with nothing to draw — `docs/products.md`.
pub(crate) async fn clear(tx: &mut Transaction<'_, Sqlite>) -> Result<()> {
    for statement in [
        "DELETE FROM booster_pool",
        "DELETE FROM booster_slots",
        "DELETE FROM booster_variants",
        "DELETE FROM booster_sheets",
    ] {
        sqlx::query(statement).execute(&mut **tx).await?;
    }
    Ok(())
}

/// The identifier table as a map, held only for the length of the sync.
async fn identify(identities: &mut Rows<Identity>) -> Result<HashMap<Uuid, Uuid>> {
    let mut printing = HashMap::new();
    while let Some(one) = identities.try_next().await? {
        printing.insert(one.uuid, one.scryfall_id);
    }
    Ok(printing)
}

/// The sheets, answering with the ids the other three tables join on.
async fn write_sheets(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Sheet>,
    report: &mut Report,
) -> Result<Sheets> {
    let mut ids = Sheets::new();
    while let Some(sheet) = rows.try_next().await? {
        let id = sqlx::query(
            "INSERT INTO booster_sheets (set_code, booster, name, foil, balanced, weight)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(code(&sheet.set_code))
        .bind(&sheet.booster_name)
        .bind(&sheet.sheet_name)
        .bind(sheet.sheet_is_foil)
        .bind(sheet.sheet_has_balance_colors)
        .bind(held(sheet.sheet_total_weight))
        .execute(&mut **tx)
        .await?
        .last_insert_rowid();
        ids.insert(
            (code(&sheet.set_code), sheet.booster_name, sheet.sheet_name),
            id,
        );
        report.sheets += 1;
    }
    Ok(ids)
}

async fn write_variants(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Variant>,
    report: &mut Report,
) -> Result<()> {
    while let Some(variant) = rows.try_next().await? {
        sqlx::query(
            "INSERT INTO booster_variants (set_code, booster, variant, weight)
             VALUES (?, ?, ?, ?)",
        )
        .bind(code(&variant.set_code))
        .bind(&variant.booster_name)
        .bind(variant.booster_index)
        .bind(held(variant.booster_weight))
        .execute(&mut **tx)
        .await?;
        report.variants += 1;
    }
    Ok(())
}

async fn write_slots(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Slot>,
    ids: &Sheets,
    report: &mut Report,
) -> Result<()> {
    while let Some(slot) = rows.try_next().await? {
        let key = (code(&slot.set_code), slot.booster_name, slot.sheet_name);
        let Some(&sheet_id) = ids.get(&key) else {
            report.slots.saw(false);
            continue;
        };
        sqlx::query("INSERT INTO booster_slots (sheet_id, variant, picks) VALUES (?, ?, ?)")
            .bind(sheet_id)
            .bind(slot.booster_index)
            .bind(slot.sheet_picks)
            .execute(&mut **tx)
            .await?;
        report.slots.saw(true);
    }
    Ok(())
}

/// The pool, every row counted against its own arm: a slot reaching no sheet
/// is a different population and says nothing about this one.
async fn write_pool(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Pull>,
    ids: &Sheets,
    printing: &HashMap<Uuid, Uuid>,
    report: &mut Report,
) -> Result<()> {
    while let Some(pull) = rows.try_next().await? {
        let key = (code(&pull.set_code), pull.booster_name, pull.sheet_name);
        let (Some(&sheet_id), Some(&card)) = (ids.get(&key), printing.get(&pull.card_uuid)) else {
            report.pool.saw(false);
            continue;
        };
        // Selected from `cards` rather than bound, so a printing the cache
        // has never held is counted here instead of failing the foreign key.
        let placed = sqlx::query(
            "INSERT INTO booster_pool (sheet_id, scryfall_id, weight)
             SELECT ?, id, ? FROM cards WHERE id = ?",
        )
        .bind(sheet_id)
        .bind(held(pull.card_weight))
        .bind(card.to_string())
        .execute(&mut **tx)
        .await?
        .rows_affected();
        report.pool.saw(placed > 0);
    }
    Ok(())
}

/// The guards, each of which leaves the booster cache that is published where
/// it was: returning rolls the transaction back with the deletes in it.
#[expect(
    clippy::cast_precision_loss,
    reason = "a build of 2^53 rows is not the one being read"
)]
fn refuse(report: &Report, before: Option<Held>) -> Result<()> {
    if report.sheets == 0
        || report.variants == 0
        || report.slots.placed() == 0
        || report.pool.placed() == 0
    {
        return Err(Error::EmptySync);
    }
    for (what, arm) in [("slot rows", report.slots), ("pool rows", report.pool)] {
        if arm.lost() {
            return Err(Error::MissingRows {
                missing: arm.missing,
                read: arm.read,
                what,
            });
        }
    }
    if let Some(before) = before {
        for (what, written, was) in [
            ("sheets", report.sheets, before.sheets),
            ("slot rows", report.slots.placed(), before.slots),
            ("pool rows", report.pool.placed(), before.pool),
        ] {
            if (written as f64) < was as f64 * LEAST_KEPT {
                return Err(Error::ShrunkSync {
                    written,
                    before: was,
                    what,
                });
            }
        }
    }
    Ok(())
}

/// A weight as SQLite holds it. Saturating rather than wrapping, because a
/// weight past 2^63 is a feed to look at rather than a number to keep.
fn held(weight: u64) -> i64 {
    i64::try_from(weight).unwrap_or(i64::MAX)
}

/// Pool rows the catalog will leave out, counted inside the transaction that
/// wrote them so the number describes this sync rather than a later one.
async fn digital(tx: &mut Transaction<'_, Sqlite>) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM booster_pool p
         JOIN cards c ON c.id = p.scryfall_id
         WHERE c.seq IS NULL",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// What this sync is weighed against. `None` where the cache holds none yet.
// todo(sync-history): weighed against a live count — `docs/products.md`.
async fn count(db: &SqlitePool) -> Result<Option<Held>> {
    let (sheets, slots, pool): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM booster_sheets),
                (SELECT count(*) FROM booster_slots),
                (SELECT count(*) FROM booster_pool)",
    )
    .fetch_one(db)
    .await?;
    Ok((sheets > 0).then_some(Held {
        sheets,
        slots,
        pool,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Report, refuse};
    use crate::Error;
    use crate::sync::Arm;

    /// Slots and pool rows are two populations, and a slot naming no sheet
    /// used to be counted against how many pool rows were read.
    #[test]
    fn a_slot_reaching_no_sheet_is_not_judged_by_the_pool() {
        let report = Report {
            sheets: 17,
            variants: 40,
            slots: Arm {
                read: 1_000,
                missing: 500,
            },
            pool: Arm {
                read: 100_000,
                missing: 0,
            },
            ..Report::default()
        };

        assert!(matches!(
            refuse(&report, None),
            Err(Error::MissingRows {
                what: "slot rows",
                ..
            })
        ));
    }
}
