//! The sealed product cache: what a pack, box or precon holds, out of MTGJSON.
//!
//! One full replace per build, resolved against the card cache as the booster
//! sync is, and running after it for the same reason. Reasoning and figures
//! are in `docs/products.md`.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use manaweb_mtgjson::{Board, Contents, Deck, Identity, Product, Rows};
use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use crate::{Error, Result};

/// Rows of one arm allowed to reach nothing before the sync is refused.
///
/// Measured against the live tables, three arms resolve whole and the fourth
/// loses four decklists in fourteen thousand, so this is wide by a long way.
const ALLOWED_MISSING: f64 = 0.01;

/// Below this many rows of an arm the share above means little: one miss is
/// already over it, so only an empty sync is refused.
const ENOUGH_READ: i64 = 100;

/// How much of the last product count a new one has to keep.
const LEAST_KEPT: f64 = 0.95;

/// A decklist's key, which is its name under its set: the code repeats.
type Lists = HashMap<(String, String), i64>;

/// Printing ids by MTGJSON uuid, cards and tokens in one map.
type Printings = HashMap<Uuid, Uuid>;

/// One arm's own tally, each arm reaching its rows by a different join.
///
/// Counted apart because one share over all of them hides the small arms: a
/// hundred times more board entries are read than exact printings, so the
/// whole of the latter can fail inside a share the former passes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Arm {
    pub read: i64,
    pub missing: i64,
}

impl Arm {
    fn saw(&mut self, reached: bool) {
        self.read += 1;
        if !reached {
            self.missing += 1;
        }
    }
}

/// One board row on its way in: the place its first mention sat, the copies
/// the entries behind it came to, and how many entries those were.
#[derive(Debug, Clone, Copy)]
struct Line {
    at: i64,
    copies: i64,
    entries: i64,
}

/// What the cache held before a replace, each count weighed against the one
/// this sync wrote. A column the feed empties costs no row a join and so
/// reaches no arm above; only the count says it went.
#[derive(Debug, Clone, Copy)]
struct Held {
    products: i64,
    deck_cards: i64,
    contents: i64,
}

/// What one replace did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    pub products: i64,
    pub decks: i64,
    /// Cards on decklist boards, a board naming one twice counted once.
    pub deck_cards: i64,
    /// Ways a product is packed, every product having at least the one.
    pub configs: i64,
    /// What those configs hold, over all five kinds.
    pub contents: i64,
    /// Board entries folded into a row already written.
    pub merged: i64,
    /// Decklist entries, keyed by uuid against both identifier tables.
    pub boards: Arm,
    /// Exact printings a product names, by set and collector number.
    pub cards: Arm,
    /// Decklists a product names, by set and name.
    pub lists: Arm,
    /// Products a product names, by uuid.
    pub sealed: Arm,
    /// Of the list entries written, those the catalog exports no position
    /// for. No product's exact contents names one — `docs/products.md`.
    pub digital: i64,
}

/// The four tables one sync reads, opened by the caller so tests can hand it
/// fixtures and the refresh can hand it downloads.
#[derive(Debug)]
pub struct Tables {
    /// Read first and held only for the length of the sync.
    pub identities: Rows<Identity>,
    /// `tokenIdentifiers`, which a `tokens` board needs and a booster does
    /// not.
    pub tokens: Rows<Identity>,
    pub products: Rows<Product>,
    pub decks: Rows<Deck>,
}

/// Replaces the product cache from one MTGJSON build.
///
/// Refuses rather than publishes a half-filled one: the transaction rolls
/// back, leaving whatever the last good sync wrote.
///
/// # Errors
///
/// Fails on a database or stream error, and refuses a build that reads empty,
/// that names printings the cache has never held, or that holds markedly
/// fewer products than the last. A build whose boards place no card at all is
/// one run before the Scryfall sync it resolves against, and reads as empty.
pub async fn replace(pool: &SqlitePool, tables: Tables) -> Result<Report> {
    let Tables {
        mut identities,
        mut tokens,
        mut products,
        mut decks,
    } = tables;

    let printing = identify(&mut identities, &mut tokens).await?;
    let before = count(pool).await?;
    let mut tx = pool.begin().await?;
    let mut report = Report::default();

    clear(&mut tx).await?;

    let lists = write_decks(&mut tx, &mut decks, &printing, &mut report).await?;
    let held = write_products(&mut tx, &mut products, &mut report).await?;
    write_contents(&mut tx, &held, &lists, &mut report).await?;

    refuse(&report, before)?;
    report.digital = digital(&mut tx).await?;
    tx.commit().await?;
    Ok(report)
}

/// Every product row, which the card sync takes out too: lists and exact
/// contents cascade from the printings they name, so what would be left is
/// products and decklists holding nothing.
pub(crate) async fn clear(tx: &mut Transaction<'_, Sqlite>) -> Result<()> {
    for statement in [
        "DELETE FROM product_other",
        "DELETE FROM product_packs",
        "DELETE FROM product_sealed",
        "DELETE FROM product_decks",
        "DELETE FROM product_cards",
        "DELETE FROM product_configs",
        "DELETE FROM products",
        "DELETE FROM deck_cards",
        "DELETE FROM decks",
    ] {
        sqlx::query(statement).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Both identifier tables as one map, held only for the length of the sync.
async fn identify(cards: &mut Rows<Identity>, tokens: &mut Rows<Identity>) -> Result<Printings> {
    let mut printing = Printings::new();
    for rows in [cards, tokens] {
        while let Some(one) = rows.try_next().await? {
            printing.insert(one.uuid, one.scryfall_id);
        }
    }
    Ok(printing)
}

/// The decklists and their boards, answering with the keys a product's
/// contents names them by.
async fn write_decks(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Deck>,
    printing: &Printings,
    report: &mut Report,
) -> Result<Lists> {
    let mut lists = Lists::new();
    while let Some(deck) = rows.try_next().await? {
        let set_code = code(&deck.set_code);
        let id = sqlx::query(
            "INSERT INTO decks (set_code, code, name, kind, release_date)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&set_code)
        .bind(&deck.code)
        .bind(&deck.name)
        .bind(&deck.kind)
        .bind(&deck.release_date)
        .execute(&mut **tx)
        .await?
        .last_insert_rowid();
        lists.insert((set_code, deck.name.clone()), id);
        report.decks += 1;
        write_boards(tx, id, &deck, printing, report).await?;
    }
    Ok(lists)
}

/// One decklist's seven boards, each entry summed onto whatever the board
/// already said about that printing in that finish.
async fn write_boards(
    tx: &mut Transaction<'_, Sqlite>,
    deck_id: i64,
    deck: &Deck,
    printing: &Printings,
    report: &mut Report,
) -> Result<()> {
    for (board, entries) in deck.boards() {
        // Where the entry sat, how many copies it came to, and how many
        // entries were folded in — the last so that a row reaching no printing
        // is as many missing as went into it.
        let mut counted: HashMap<(Uuid, &'static str), Line> = HashMap::new();
        let mut order: Vec<(Uuid, &'static str)> = Vec::new();
        for (at, entry) in entries.iter().enumerate() {
            let Some(&card) = entry.uuid.as_ref().and_then(|uuid| printing.get(uuid)) else {
                report.boards.saw(false);
                continue;
            };
            report.boards.saw(true);
            let key = (card, finish(entry));
            match counted.entry(key) {
                Entry::Occupied(mut held) => {
                    let held = held.get_mut();
                    held.copies += i64::from(entry.count);
                    held.entries += 1;
                    report.merged += 1;
                }
                Entry::Vacant(slot) => {
                    slot.insert(Line {
                        at: index(at),
                        copies: i64::from(entry.count),
                        entries: 1,
                    });
                    order.push(key);
                }
            }
        }
        for key in order {
            let (card, finish) = key;
            let Line {
                at,
                copies,
                entries,
            } = counted[&key];
            let placed = sqlx::query(
                "INSERT INTO deck_cards (deck_id, board, position, scryfall_id, finish, count)
                 SELECT ?, ?, ?, id, ?, ? FROM cards WHERE id = ?",
            )
            .bind(deck_id)
            .bind(board)
            .bind(at)
            .bind(finish)
            .bind(copies)
            .bind(card.to_string())
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if placed == 0 {
                report.boards.missing += entries;
            } else {
                report.deck_cards += 1;
            }
        }
    }
    Ok(())
}

/// The products, answering with the contents each one holds: a `sealed` entry
/// names another product, so none of them can be written until all are.
async fn write_products(
    tx: &mut Transaction<'_, Sqlite>,
    rows: &mut Rows<Product>,
    report: &mut Report,
) -> Result<Vec<(Uuid, Contents)>> {
    let mut held = Vec::new();
    while let Some(product) = rows.try_next().await? {
        sqlx::query(
            "INSERT INTO products
                 (uuid, set_code, name, category, subtype, release_date, card_count, size)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(product.uuid.to_string())
        .bind(code(&product.set_code))
        .bind(&product.name)
        .bind(&product.category)
        .bind(&product.subtype)
        .bind(&product.release_date)
        .bind(product.card_count)
        .bind(product.product_size)
        .execute(&mut **tx)
        .await?;
        report.products += 1;
        held.push((product.uuid, product.contents));
    }
    Ok(held)
}

/// Every product's contents, each config written before the configs it holds
/// so a child has a parent to name.
///
/// A product's `variable` arms are separate choices rather than one list of
/// options, which is what `choice` keeps apart.
async fn write_contents(
    tx: &mut Transaction<'_, Sqlite>,
    held: &[(Uuid, Contents)],
    lists: &Lists,
    report: &mut Report,
) -> Result<()> {
    for (product, contents) in held {
        let mut pending: Vec<(Option<i64>, i64, i64, &Contents)> = vec![(None, 0, 0, contents)];
        while let Some((parent, choice, position, contents)) = pending.pop() {
            let id = sqlx::query(
                "INSERT INTO product_configs (product, parent_id, choice, position)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(product.to_string())
            .bind(parent)
            .bind(choice)
            .bind(position)
            .execute(&mut **tx)
            .await?
            .last_insert_rowid();
            report.configs += 1;

            let mut at = 0i64;
            write_config(tx, id, &mut at, contents, lists, report).await?;
            for (choice, variable) in contents.variable.iter().enumerate() {
                for (position, config) in variable.configs.iter().enumerate() {
                    pending.push((Some(id), index(choice), index(position), config));
                }
            }
        }
    }
    Ok(())
}

/// One config's own entries, numbered across the five tables so that reading
/// them together gives one order.
async fn write_config(
    tx: &mut Transaction<'_, Sqlite>,
    config: i64,
    at: &mut i64,
    contents: &Contents,
    lists: &Lists,
    report: &mut Report,
) -> Result<()> {
    for card in &contents.card {
        let placed = sqlx::query(
            "INSERT INTO product_cards (config_id, position, scryfall_id, finish)
             SELECT ?, ?, id, ? FROM cards WHERE set_code = ? AND collector_number = ?",
        )
        .bind(config)
        .bind(*at)
        .bind(printed(card.foil, card.etched))
        .bind(code(&card.set_code))
        .bind(&card.number)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        tally(&mut report.cards, placed > 0, at, &mut report.contents);
    }
    for deck in &contents.deck {
        let Some(&id) = lists.get(&(code(&deck.set_code), deck.name.clone())) else {
            tally(&mut report.lists, false, at, &mut report.contents);
            continue;
        };
        sqlx::query("INSERT INTO product_decks (config_id, position, deck_id) VALUES (?, ?, ?)")
            .bind(config)
            .bind(*at)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        tally(&mut report.lists, true, at, &mut report.contents);
    }
    for sealed in &contents.sealed {
        let placed = sqlx::query(
            "INSERT INTO product_sealed (config_id, position, holds, count)
             SELECT ?, ?, uuid, ? FROM products WHERE uuid = ?",
        )
        .bind(config)
        .bind(*at)
        .bind(i64::from(sealed.count))
        .bind(sealed.uuid.to_string())
        .execute(&mut **tx)
        .await?
        .rows_affected();
        tally(&mut report.sealed, placed > 0, at, &mut report.contents);
    }
    for pack in &contents.pack {
        sqlx::query(
            "INSERT INTO product_packs (config_id, position, set_code, booster)
             VALUES (?, ?, ?, ?)",
        )
        .bind(config)
        .bind(*at)
        .bind(code(&pack.set_code))
        .bind(&pack.code)
        .execute(&mut **tx)
        .await?;
        // A booster config and a piece of cardboard resolve against nothing,
        // so neither can go missing and neither carries an arm.
        *at += 1;
        report.contents += 1;
    }
    for piece in &contents.other {
        sqlx::query("INSERT INTO product_other (config_id, position, name) VALUES (?, ?, ?)")
            .bind(config)
            .bind(*at)
            .bind(&piece.name)
            .execute(&mut **tx)
            .await?;
        *at += 1;
        report.contents += 1;
    }
    Ok(())
}

/// One entry counted against its own arm, and its place kept whether or not a
/// row took it: the position is where the entry sits, not where the row
/// landed.
fn tally(arm: &mut Arm, reached: bool, at: &mut i64, held: &mut i64) {
    arm.saw(reached);
    *at += 1;
    if reached {
        *held += 1;
    }
}

/// The guards, each of which leaves the product cache that is published where
/// it was: returning rolls the transaction back with the deletes in it.
#[expect(
    clippy::cast_precision_loss,
    reason = "a build of 2^53 rows is not the one being read"
)]
fn refuse(report: &Report, before: Option<Held>) -> Result<()> {
    if report.products == 0 || report.decks == 0 || report.contents == 0 || report.deck_cards == 0 {
        return Err(Error::EmptySync);
    }
    for (what, arm) in [
        ("board entries", report.boards),
        ("exact printings", report.cards),
        ("named decklists", report.lists),
        ("named products", report.sealed),
    ] {
        if arm.read >= ENOUGH_READ && arm.missing as f64 > arm.read as f64 * ALLOWED_MISSING {
            return Err(Error::MissingRows {
                missing: arm.missing,
                read: arm.read,
                what,
            });
        }
    }
    if let Some(before) = before {
        for (what, written, was) in [
            ("products", report.products, before.products),
            ("decklist entries", report.deck_cards, before.deck_cards),
            ("contents", report.contents, before.contents),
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

/// A place in a list, as SQLite holds it. Saturating rather than wrapping.
fn index(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// A set code as the card cache spells it — see `crate::boosters`.
fn code(set_code: &str) -> String {
    set_code.to_lowercase()
}

/// Which finish a board entry is. Both flags, never the foil one alone: an
/// etched printing sets that too, and is a finish of its own.
fn finish(entry: &Board) -> &'static str {
    printed(entry.is_foil, entry.is_etched)
}

fn printed(foil: bool, etched: bool) -> &'static str {
    if etched {
        "etched"
    } else if foil {
        "foil"
    } else {
        "nonfoil"
    }
}

/// List entries the catalog will leave out, counted inside the transaction
/// that wrote them so the number describes this sync rather than a later one.
async fn digital(tx: &mut Transaction<'_, Sqlite>) -> Result<i64> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM deck_cards d
         JOIN cards c ON c.id = d.scryfall_id
         WHERE c.seq IS NULL",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

/// Products held before this sync, which is what its own count is weighed
/// against. `None` where the cache holds none yet.
async fn count(pool: &SqlitePool) -> Result<Option<Held>> {
    let (products, deck_cards, contents): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM products),
                (SELECT count(*) FROM deck_cards),
                (SELECT count(*) FROM product_cards)
                    + (SELECT count(*) FROM product_decks)
                    + (SELECT count(*) FROM product_sealed)
                    + (SELECT count(*) FROM product_packs)
                    + (SELECT count(*) FROM product_other)",
    )
    .fetch_one(pool)
    .await?;
    Ok((products > 0).then_some(Held {
        products,
        deck_cards,
        contents,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Arm, ENOUGH_READ, Held, Report, refuse};
    use crate::Error;

    /// A build that passes every guard, to be spoiled one arm at a time.
    fn filled() -> Report {
        Report {
            products: 100,
            decks: 100,
            deck_cards: 100,
            contents: 100,
            ..Report::default()
        }
    }

    #[test]
    fn a_hundredth_of_an_arm_reaching_nothing_is_allowed() {
        let mut report = filled();
        report.cards = Arm {
            read: ENOUGH_READ,
            missing: ENOUGH_READ / 100,
        };
        assert!(refuse(&report, None).is_ok());

        report.cards.missing += 1;
        assert!(matches!(
            refuse(&report, None),
            Err(Error::MissingRows {
                what: "exact printings",
                ..
            })
        ));
    }

    /// The whole of a small arm can fail inside a share a large one passes,
    /// which is what one denominator over all four would have allowed.
    #[test]
    fn a_small_arm_failing_whole_is_not_hidden_by_a_large_one() {
        let mut report = filled();
        report.boards = Arm {
            read: 100_000,
            missing: 0,
        };
        report.cards = Arm {
            read: ENOUGH_READ,
            missing: ENOUGH_READ,
        };
        assert!(matches!(
            refuse(&report, None),
            Err(Error::MissingRows {
                what: "exact printings",
                ..
            })
        ));
    }

    /// Below that many rows one miss is already over the share, so it says
    /// nothing and the guard holds off.
    #[test]
    fn a_small_arm_is_judged_on_being_empty_alone() {
        let mut report = filled();
        report.lists = Arm {
            read: ENOUGH_READ - 1,
            missing: ENOUGH_READ - 1,
        };
        assert!(refuse(&report, None).is_ok());
    }

    /// A sync that kept everything the last one wrote.
    fn last() -> Held {
        Held {
            products: 100,
            deck_cards: 100,
            contents: 100,
        }
    }

    #[test]
    fn a_twentieth_fewer_products_than_last_time_refuses() {
        let mut report = filled();
        report.products = 95;
        assert!(refuse(&report, Some(last())).is_ok());
        report.products = 94;
        assert!(matches!(
            refuse(&report, Some(last())),
            Err(Error::ShrunkSync {
                what: "products",
                ..
            })
        ));
    }

    /// A column the feed stops filling costs no row a join, so every arm
    /// reads clean and only the count it collapsed says anything went.
    #[test]
    fn a_board_the_feed_empties_refuses_though_nothing_went_missing() {
        let mut report = filled();
        report.deck_cards = 10;

        assert_eq!(report.boards.missing, 0);
        assert!(matches!(
            refuse(&report, Some(last())),
            Err(Error::ShrunkSync {
                what: "decklist entries",
                ..
            })
        ));
    }
}
