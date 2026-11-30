//! Card cache tests, against real printings captured 2026-09-07.
//!
//! Four cards, each carrying something the schema has to survive: a plain
//! multicolor creature, a `reversible_card` with no top-level `oracle_id`, a
//! transform layout, and a Japanese printing with a `printed_name`.

use std::io::Cursor;

use manaweb_core::cards::{self, Search, SyncReport};
use manaweb_core::{Error, open_memory};
use manaweb_scryfall::{BulkData, CardStream};
use sqlx::SqlitePool;

const CARDS: &str = include_str!("fixtures/cards.jsonl");

/// One card, two printings separating only on the finish, the foil-only one
/// ahead of the other in the file.
const FOIL_TWIN: &str = include_str!("fixtures/foil-twin.jsonl");

/// Deserialized rather than constructed, so the test doesn't need `uuid`.
fn bulk(updated_at: &str) -> BulkData {
    serde_json::from_value(serde_json::json!({
        "id": "e2ef41e3-5778-4bc2-af3f-78eca4dd9c23",
        "type": "default_cards",
        "name": "Default Cards",
        "updated_at": updated_at,
        "jsonl_download_uri": "https://example.invalid/default-cards.jsonl.gz",
        "compressed_size": 78_059_432_u64,
    }))
    .expect("bulk data fixture should parse")
}

fn stream(ndjson: impl Into<Vec<u8>>) -> CardStream {
    CardStream::new(Cursor::new(ndjson.into()))
}

async fn seeded() -> (SqlitePool, SyncReport) {
    let pool = open_memory().await.expect("migrations should apply");
    let report = cards::replace(
        &pool,
        &bulk("2026-09-06T21:05:43.673+00:00"),
        &mut stream(CARDS),
    )
    .await
    .expect("fixture should sync");
    (pool, report)
}

/// The columns these tests assert on, across both tables. sqlx 0.9 only takes
/// `&'static str` SQL, which rules out building the column name into the query.
#[derive(Debug, sqlx::FromRow)]
struct Row {
    oracle_id: String,
    type_line: Option<String>,
    mana_cost: Option<String>,
    card_faces: Option<String>,
    colors: Option<String>,
    color_identity: String,
    layout: String,
}

async fn row(pool: &SqlitePool, card: &str) -> Row {
    sqlx::query_as(
        "SELECT o.id AS oracle_id, o.type_line, o.mana_cost, o.colors,
                o.color_identity, c.card_faces, c.layout
         FROM oracle o
         JOIN cards c ON c.oracle_id = o.id
         WHERE o.name LIKE ?",
    )
    .bind(format!("{card}%"))
    .fetch_one(pool)
    .await
    .expect("card should be in the cache")
}

#[tokio::test]
async fn migrations_apply_to_an_empty_database() {
    let pool = open_memory().await.expect("migrations should apply");
    assert_eq!(cards::count(&pool).await.unwrap(), 0);
    assert_eq!(
        cards::last_synced(&pool, "default_cards").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn replace_writes_every_card_and_records_the_file() {
    let (pool, report) = seeded().await;

    assert_eq!(
        report,
        SyncReport {
            written: 4,
            cards: 4,
            skipped: 0
        }
    );
    assert_eq!(cards::count(&pool).await.unwrap(), 4);
    assert_eq!(
        cards::last_synced(&pool, "default_cards")
            .await
            .unwrap()
            .as_deref(),
        Some("2026-09-06T21:05:43.673+00:00"),
    );
}

/// The incident this guards against: an upgraded container read a cache that
/// predated a migration as current, skipped the sync and exported the new
/// column as nulls.
#[tokio::test]
async fn a_cache_from_before_a_migration_is_not_synced() {
    let (pool, _) = seeded().await;
    sqlx::query("UPDATE bulk_sync SET schema_version = schema_version - 1")
        .execute(&pool)
        .await
        .expect("the sync should have recorded a schema");

    assert_eq!(
        cards::last_synced(&pool, "default_cards").await.unwrap(),
        None
    );
}

/// Scryfall gives `reversible_card` printings no top-level `oracle_id`, so the
/// cache lifts it off the faces. Without that, a card you own can't be put in a
/// deck, since design entries key on `oracle_id`.
#[tokio::test]
async fn reversible_cards_get_their_oracle_id_from_the_faces() {
    let (pool, _) = seeded().await;

    let jinnie = row(&pool, "Jinnie Fay").await;
    assert_eq!(jinnie.oracle_id, "61fbaaf2-4286-4e9a-b9cb-aa31262b596a");
    assert_eq!(jinnie.layout, "reversible_card");
    assert!(
        jinnie.card_faces.is_some(),
        "the faces stay on the printing"
    );
    // Nothing else in the fixture shares this oracle id, so there is nothing
    // to fill the nulls from — see the test below for when there is.
    assert_eq!(jinnie.mana_cost, None);
}

/// Every printing in Default Cards resolves to an oracle id one way or the
/// other, so nothing in the fixture should be left without one.
#[tokio::test]
async fn every_printing_resolves_to_an_oracle_id() {
    let (pool, _) = seeded().await;

    let (missing,): (i64,) = sqlx::query_as("SELECT count(*) FROM cards WHERE oracle_id IS NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(missing, 0);
}

#[tokio::test]
async fn colors_are_canonicalized_to_wubrg_order() {
    let (pool, _) = seeded().await;

    // Scryfall sends this one as ["B","R","U"].
    let admiral = row(&pool, "Admiral Beckett").await;
    assert_eq!(admiral.colors.as_deref(), Some("UBR"));
    assert_eq!(admiral.color_identity, "UBR");

    // The reversible printing carries no colors and nothing else in the
    // fixture shares its oracle id, so the card has none to inherit.
    assert_eq!(row(&pool, "Jinnie Fay").await.colors, None);
}

#[tokio::test]
async fn json_columns_are_queryable_as_json() {
    let (pool, _) = seeded().await;

    let (legal,): (String,) = sqlx::query_as(
        "SELECT json_extract(legalities.json, '$.commander')
         FROM cards
         JOIN legalities ON legalities.id = cards.legalities_id
         JOIN oracle ON oracle.id = cards.oracle_id
         WHERE oracle.name LIKE 'Admiral%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(legal, "legal");
}

async fn legality_rows(pool: &SqlitePool) -> i64 {
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM legalities")
        .fetch_one(pool)
        .await
        .unwrap();
    rows
}

/// Two printings that share a legality combination must store it once — the
/// whole reason the column is a reference. The fixture's four cards each have
/// their own combination, so this reprints one under a new id.
#[tokio::test]
async fn identical_legalities_are_stored_once() {
    let pool = open_memory().await.unwrap();
    let card = CARDS.lines().next().unwrap();
    let mut reprint: serde_json::Value = serde_json::from_str(card).unwrap();
    reprint["id"] = serde_json::json!("00000000-0000-4000-8000-000000000001");
    reprint["collector_number"] = serde_json::json!("reprint");

    let ndjson = format!("{card}\n{reprint}\n");
    let report = cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .unwrap();

    assert_eq!(report.written, 2);
    assert_eq!(legality_rows(&pool).await, 1);
}

/// A replace clears the lookup table too, so dead combinations don't pile up.
#[tokio::test]
async fn replacing_does_not_accumulate_legalities() {
    let (pool, _) = seeded().await;
    let before = legality_rows(&pool).await;
    assert_eq!(before, 4, "the four fixture cards differ in legality");

    cards::replace(
        &pool,
        &bulk("2026-09-07T00:00:00.000+00:00"),
        &mut stream(CARDS),
    )
    .await
    .unwrap();

    assert_eq!(legality_rows(&pool).await, before);
}

#[tokio::test]
async fn a_printing_is_found_by_set_number_and_language() {
    let (pool, _) = seeded().await;

    let (set_code, number, lang): (String, String, String) =
        sqlx::query_as("SELECT set_code, collector_number, lang FROM cards WHERE lang = 'ja'")
            .fetch_one(&pool)
            .await
            .unwrap();

    let id = cards::printing_id(&pool, &set_code, &number, &lang)
        .await
        .unwrap();
    assert!(id.is_some());
    assert!(
        cards::printing_id(&pool, &set_code, &number, "en")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn search_finds_a_card_by_name_prefix() {
    let (pool, _) = seeded().await;

    let hits = cards::search(
        &pool,
        "admiral beck",
        Search {
            limit: 10,
            ..Search::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].name.starts_with("Admiral Beckett"));
}

#[tokio::test]
async fn search_finds_a_non_english_printing_by_its_printed_name() {
    let (pool, _) = seeded().await;

    let hits = cards::search(
        &pool,
        "暴虐",
        Search {
            limit: 10,
            ..Search::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].lang, "ja",
        "the Japanese printing is its own card's only one"
    );
}

/// User input reaches FTS5, which has its own query syntax.
#[tokio::test]
async fn search_treats_fts_syntax_as_text() {
    let (pool, _) = seeded().await;

    for query in ["\"", "admiral OR NOT", "a*(b)", "^admiral", ""] {
        cards::search(
            &pool,
            query,
            Search {
                limit: 10,
                ..Search::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{query:?} should not error: {error}"));
    }
}

#[tokio::test]
async fn an_empty_stream_leaves_the_previous_catalog_alone() {
    let (pool, _) = seeded().await;

    let error = cards::replace(
        &pool,
        &bulk("2026-09-07T00:00:00.000+00:00"),
        &mut stream(""),
    )
    .await
    .expect_err("an empty stream should be refused");

    assert!(matches!(error, Error::EmptySync), "got {error:?}");
    assert_eq!(cards::count(&pool).await.unwrap(), 4, "cache was emptied");
    assert_eq!(
        cards::last_synced(&pool, "default_cards")
            .await
            .unwrap()
            .as_deref(),
        Some("2026-09-06T21:05:43.673+00:00"),
        "the refused sync recorded itself",
    );
}

#[tokio::test]
async fn replacing_does_not_accumulate() {
    let (pool, _) = seeded().await;

    let report = cards::replace(
        &pool,
        &bulk("2026-09-07T00:00:00.000+00:00"),
        &mut stream(CARDS),
    )
    .await
    .unwrap();

    assert_eq!(report.written, 4);
    assert_eq!(cards::count(&pool).await.unwrap(), 4);
    assert_eq!(
        cards::search(
            &pool,
            "admiral",
            Search {
                limit: 10,
                ..Search::default()
            }
        )
        .await
        .unwrap()
        .len(),
        1
    );
}

#[tokio::test]
async fn a_bad_line_is_skipped_and_counted() {
    let pool = open_memory().await.unwrap();
    let ndjson = format!("{}\nnot json\n", CARDS.lines().next().unwrap());

    let report = cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .unwrap();

    assert_eq!(
        report,
        SyncReport {
            written: 1,
            cards: 1,
            skipped: 1
        }
    );
    assert_eq!(cards::count(&pool).await.unwrap(), 1);
}

/// Scryfall is the source of the promise that a set, collector number and
/// language name one printing, and it is theirs to break.
#[tokio::test]
async fn a_printing_the_schema_refuses_is_skipped_and_counted() {
    let pool = open_memory().await.unwrap();
    // A second id under the number the first already took.
    let ndjson = variants(&[&[("collector_number", serde_json::json!("XLN-217"))]]);

    let report = cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .unwrap();

    assert_eq!(
        report,
        SyncReport {
            written: 1,
            cards: 1,
            skipped: 1
        }
    );
    assert_eq!(cards::count(&pool).await.unwrap(), 1);
}

/// One printing plus `count` copies of it under numbers of their own, which
/// is a file long enough for a share of it to mean something.
fn many(count: usize) -> String {
    let blank: &[(&str, serde_json::Value)] = &[];
    variants(&vec![blank; count])
}

/// A share of a short file is noise, so the guard against one stands on the
/// count below rather than on the proportion.
#[tokio::test]
async fn a_file_losing_more_than_a_hundredth_of_itself_is_refused() {
    let (pool, _) = seeded().await;
    let bad = "not json\n".repeat(20);

    let error = cards::replace(&pool, &bulk("x"), &mut stream(many(1200) + &bad))
        .await
        .expect_err("a file this unreadable should be refused");

    assert!(
        matches!(
            error,
            Error::SkippedSync {
                skipped: 20,
                read: 1221
            }
        ),
        "got {error:?}"
    );
    assert_eq!(cards::count(&pool).await.unwrap(), 4, "cache was replaced");
}

/// One odd record a week is the case the count exists to survive.
#[tokio::test]
async fn a_file_losing_a_handful_of_records_still_lands() {
    let pool = open_memory().await.unwrap();
    let bad = "not json\n".repeat(5);

    let report = cards::replace(&pool, &bulk("x"), &mut stream(many(1200) + &bad))
        .await
        .expect("five of 1206 is not a changed file");

    assert_eq!(report.skipped, 5);
    assert_eq!(report.written, 1201);
}

/// The whole of a short file being unreadable is what the other guard is
/// for, so this one leaves it alone.
#[tokio::test]
async fn a_short_file_is_not_judged_by_the_share_it_lost() {
    let pool = open_memory().await.unwrap();
    let ndjson = format!("{}\nnot json\n", CARDS.lines().next().unwrap());

    let report = cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .expect("one of two is a share of nothing");

    assert_eq!(
        report,
        SyncReport {
            written: 1,
            cards: 1,
            skipped: 1
        }
    );
}

/// Printings do leave Scryfall's catalog, in ones and tens.
#[tokio::test]
async fn a_catalog_that_lost_a_twentieth_of_itself_is_refused() {
    let pool = seeded_with(many(1200)).await;

    let error = cards::replace(&pool, &bulk("y"), &mut stream(many(1000)))
        .await
        .expect_err("a catalog this much smaller should be refused");

    assert!(
        matches!(
            error,
            Error::ShrunkSync {
                written: 1001,
                before: 1201,
                what: "printings"
            }
        ),
        "got {error:?}"
    );
    assert_eq!(
        cards::count(&pool).await.unwrap(),
        1201,
        "cache was replaced"
    );
}

#[tokio::test]
async fn a_catalog_a_few_printings_shorter_lands() {
    let pool = seeded_with(many(1200)).await;

    let report = cards::replace(&pool, &bulk("y"), &mut stream(many(1190)))
        .await
        .expect("ten printings fewer is an ordinary week");

    assert_eq!(report.written, 1191);
    assert_eq!(cards::count(&pool).await.unwrap(), 1191);
}

/// Nothing to compare against is not a shrink: a first sync into an empty
/// cache has no previous count, and refusing it would mean never starting.
#[tokio::test]
async fn a_first_sync_has_nothing_to_have_shrunk_from() {
    let pool = open_memory().await.unwrap();

    let report = cards::replace(&pool, &bulk("x"), &mut stream(many(1200)))
        .await
        .expect("a first sync should land");

    assert_eq!(report.written, 1201);
}

/// Every row `sync_history` holds for one kind, oldest first.
#[derive(Debug, sqlx::FromRow)]
struct Attempt {
    updated_at: String,
    outcome: String,
    written: i64,
    cards: i64,
    skipped: i64,
    held: Option<i64>,
}

async fn history(pool: &SqlitePool) -> Vec<Attempt> {
    sqlx::query_as(
        "SELECT updated_at, outcome, written, cards, skipped, held
         FROM sync_history WHERE kind = 'default_cards' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("history should be readable")
}

async fn without_history() -> SqlitePool {
    let pool = open_memory().await.unwrap();
    sqlx::query("DROP TABLE sync_history")
        .execute(&pool)
        .await
        .expect("the table should drop");
    pool
}

/// A migration meets rows once: on the one database that ran the schema before
/// it. Every test here opens an empty one, where `0006` creates its table
/// beside nothing and the cache it has to survive is never there.
#[tokio::test]
async fn the_history_table_arrives_on_a_cache_that_already_holds_cards() {
    let (pool, _) = seeded().await;
    // What a cache synced under `0005_reversible_order.sql` is holding.
    for back in [
        "DROP TABLE sync_history",
        "DELETE FROM _sqlx_migrations WHERE version = 6",
    ] {
        sqlx::query(back)
            .execute(&pool)
            .await
            .expect("the history should come back off");
    }

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("a cache holding cards should migrate");

    cards::replace(
        &pool,
        &bulk("2026-09-13T21:05:43.673+00:00"),
        &mut stream(CARDS),
    )
    .await
    .expect("the migrated cache should sync");

    let held = history(&pool).await;
    assert_eq!(held.len(), 1, "got {held:?}");
    assert_eq!(held[0].held, Some(4), "the printings the migration kept");
}

#[tokio::test]
async fn a_sync_that_lands_is_a_row_of_what_it_wrote() {
    let (pool, _) = seeded().await;

    let held = history(&pool).await;
    assert_eq!(held.len(), 1, "got {held:?}");
    assert_eq!(held[0].updated_at, "2026-09-06T21:05:43.673+00:00");
    assert_eq!(held[0].outcome, "synced");
    assert_eq!((held[0].written, held[0].cards, held[0].skipped), (4, 4, 0));
    assert_eq!(held[0].held, None, "nothing was in the cache before it");
}

/// The case the row exists for: the replace rolls back, so a row written
/// inside it would roll back with the catalog and leave the refusal unseen.
#[tokio::test]
async fn a_refused_sync_leaves_the_row_the_rollback_would_have_taken() {
    let pool = seeded_with(many(1200)).await;

    cards::replace(&pool, &bulk("y"), &mut stream(many(1000)))
        .await
        .expect_err("a catalog this much smaller should be refused");

    let held = history(&pool).await;
    assert_eq!(held.len(), 2, "got {held:?}");
    assert_eq!(held[1].outcome, "shrunk");
    assert_eq!(held[1].updated_at, "y");
    assert_eq!(held[1].written, 1001);
    assert_eq!(held[1].cards, 1, "the count it read, not a zero");
    assert_eq!(held[1].held, Some(1201), "what it was weighed against");
    assert_eq!(
        cards::count(&pool).await.unwrap(),
        1201,
        "cache was replaced"
    );
}

/// Which guard stopped it is the column a history is grouped by, so each of
/// them has to answer differently.
#[tokio::test]
async fn every_refusal_names_which_guard_it_was() {
    let unreadable = "not json\n".repeat(20);
    let cases = [
        ("empty", String::new(), false),
        ("skipped", many(1200) + &unreadable, false),
        ("shrunk", many(1000), true),
        ("shape", renamed(CARDS, "cmc"), false),
    ];

    for (tag, ndjson, over_a_catalog) in cases {
        let pool = if over_a_catalog {
            seeded_with(many(1200)).await
        } else {
            open_memory().await.unwrap()
        };

        cards::replace(&pool, &bulk("y"), &mut stream(ndjson))
            .await
            .expect_err("each of these should be refused");

        let held = history(&pool).await;
        let row = held.last().expect("a row per attempt");
        assert_eq!(row.outcome, tag, "got {row:?}");
        assert_eq!(
            row.written == 0,
            row.cards == 0,
            "{tag}: printings of no cards, or cards of no printings: {row:?}"
        );
    }
}

/// An empty file over a cache holding something is the dangerous one, and what
/// it would have thrown away is on the row.
#[tokio::test]
async fn an_empty_stream_is_a_row_naming_what_it_would_have_replaced() {
    let (pool, _) = seeded().await;

    cards::replace(&pool, &bulk("y"), &mut stream(""))
        .await
        .expect_err("an empty stream should be refused");

    let held = history(&pool).await;
    assert_eq!(held.len(), 2, "got {held:?}");
    assert_eq!(held[1].outcome, "empty");
    assert_eq!(held[1].written, 0);
    assert_eq!(held[1].held, Some(4), "the catalog it did not replace");
}

/// What the backoff costs: the same file downloaded again on every refusal,
/// which nothing could count before the history existed.
#[tokio::test]
async fn retries_of_one_file_count_up() {
    let pool = seeded_with(many(1200)).await;
    // A wrong answer for the count to reach if it stopped reading either
    // column it filters on.
    sqlx::query(
        "INSERT INTO sync_history (kind, updated_at, outcome, written, cards, skipped)
         VALUES ('all_cards', 'y', 'synced', 1, 1, 0)",
    )
    .execute(&pool)
    .await
    .expect("another kind should insert");

    assert_eq!(
        cards::attempts(&pool, "default_cards", "y").await.unwrap(),
        0
    );
    for _ in 0..3 {
        cards::replace(&pool, &bulk("y"), &mut stream(many(1000)))
            .await
            .expect_err("still a catalog too much smaller");
    }

    assert_eq!(
        cards::attempts(&pool, "default_cards", "y").await.unwrap(),
        3
    );
    assert_eq!(
        cards::attempts(&pool, "default_cards", "x").await.unwrap(),
        1
    );
    assert_eq!(cards::attempts(&pool, "all_cards", "y").await.unwrap(), 1);
}

/// A file that stopped arriving is the failure this table is here to count,
/// and it reads nothing like the database being broken.
#[tokio::test]
async fn a_stream_that_gives_up_is_its_own_outcome() {
    let pool = open_memory().await.unwrap();
    // Past the reader's ceiling, which is what a truncated download looks
    // like by the time it reaches here.
    let runaway = format!("{{\"id\":\"{}\"", "x".repeat(2 << 20));

    cards::replace(&pool, &bulk("x"), &mut stream(runaway))
        .await
        .expect_err("a line this long should not be read");

    let held = history(&pool).await;
    assert_eq!(held.len(), 1, "got {held:?}");
    assert_eq!(held[0].outcome, "stream");
}

/// The other half of that: nowhere to put a printing is ours, not Scryfall's.
#[tokio::test]
async fn a_database_that_will_not_take_the_writes_is_its_own_outcome() {
    let pool = open_memory().await.unwrap();
    sqlx::query("DROP TABLE cards")
        .execute(&pool)
        .await
        .expect("the table should drop");

    cards::replace(&pool, &bulk("x"), &mut stream(CARDS))
        .await
        .expect_err("nowhere to write a printing");

    let held = history(&pool).await;
    assert_eq!(held.len(), 1, "got {held:?}");
    assert_eq!(held[0].outcome, "database");
}

/// The row is bookkeeping about the sync rather than part of it, so a sync
/// that committed has landed whatever became of its row.
#[tokio::test]
async fn a_sync_lands_even_where_no_row_can_be_written() {
    let pool = without_history().await;

    let report = cards::replace(&pool, &bulk("x"), &mut stream(CARDS))
        .await
        .expect("a sync that committed is a sync that landed");

    assert_eq!(report.written, 4);
    assert_eq!(cards::count(&pool).await.unwrap(), 4);
    assert_eq!(
        cards::last_synced(&pool, "default_cards")
            .await
            .unwrap()
            .as_deref(),
        Some("x"),
    );
}

/// And a refusal still names what refused it, rather than what became of the
/// row recording that it did.
#[tokio::test]
async fn a_refusal_keeps_its_own_error_where_no_row_can_be_written() {
    let pool = without_history().await;

    let error = cards::replace(&pool, &bulk("x"), &mut stream(""))
        .await
        .expect_err("an empty stream should still be refused");

    assert!(matches!(error, Error::EmptySync), "got {error:?}");
}

/// Builds a stream from the fixture's first card plus mutated copies of it, so
/// ranking and grouping can be exercised without a second fixture.
fn variants(mutations: &[&[(&str, serde_json::Value)]]) -> String {
    variants_of(0, mutations)
}

fn variants_of(line: usize, mutations: &[&[(&str, serde_json::Value)]]) -> String {
    let base: serde_json::Value =
        serde_json::from_str(CARDS.lines().nth(line).unwrap()).expect("fixture parses");
    let mut out = base.to_string();
    for (n, muts) in mutations.iter().enumerate() {
        let mut card = base.clone();
        card["id"] = serde_json::json!(format!("00000000-0000-4000-8000-{n:012}"));
        card["collector_number"] = serde_json::json!(format!("v{n}"));
        for (key, value) in *muts {
            card[*key] = value.clone();
        }
        out.push('\n');
        out.push_str(&card.to_string());
    }
    out.push('\n');
    out
}

async fn seeded_with(ndjson: String) -> SqlitePool {
    let pool = open_memory().await.unwrap();
    cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .expect("variants should sync");
    pool
}

#[tokio::test]
async fn grouping_collapses_printings_of_one_card() {
    // Same oracle_id, so the two are printings of one card.
    let pool = seeded_with(variants(&[&[]])).await;

    let grouped = cards::search(&pool, "admiral", Search::default())
        .await
        .unwrap();
    assert_eq!(grouped.len(), 1, "two printings, one card");
    assert_eq!(grouped[0].printings, 2, "and it says how many");

    let all = cards::search(
        &pool,
        "admiral",
        Search {
            group_printings: false,
            ..Search::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn cards_rank_above_tokens_above_art_series() {
    let pool = seeded_with(variants(&[
        &[
            ("layout", serde_json::json!("token")),
            (
                "oracle_id",
                serde_json::json!("11111111-1111-4111-8111-111111111111"),
            ),
        ],
        &[
            ("layout", serde_json::json!("art_series")),
            (
                "oracle_id",
                serde_json::json!("22222222-2222-4222-8222-222222222222"),
            ),
        ],
    ]))
    .await;

    let hits = cards::search(&pool, "admiral", Search::default())
        .await
        .unwrap();
    let layouts: Vec<&str> = hits.iter().map(|h| h.layout.as_str()).collect();
    assert_eq!(layouts, ["normal", "token", "art_series"]);
}

#[tokio::test]
async fn tokens_and_art_series_can_each_be_hidden() {
    let pool = seeded_with(variants(&[
        &[
            ("layout", serde_json::json!("token")),
            (
                "oracle_id",
                serde_json::json!("11111111-1111-4111-8111-111111111111"),
            ),
        ],
        &[
            ("layout", serde_json::json!("art_series")),
            (
                "oracle_id",
                serde_json::json!("22222222-2222-4222-8222-222222222222"),
            ),
        ],
    ]))
    .await;

    let without = |tokens, art_series| Search {
        tokens,
        art_series,
        ..Search::default()
    };
    let layouts =
        |hits: Vec<cards::CardBrief>| hits.into_iter().map(|h| h.layout).collect::<Vec<_>>();

    assert_eq!(
        layouts(
            cards::search(&pool, "admiral", without(false, true))
                .await
                .unwrap()
        ),
        ["normal", "art_series"]
    );
    assert_eq!(
        layouts(
            cards::search(&pool, "admiral", without(true, false))
                .await
                .unwrap()
        ),
        ["normal", "token"]
    );
    assert_eq!(
        layouts(
            cards::search(&pool, "admiral", without(false, false))
                .await
                .unwrap()
        ),
        ["normal"]
    );
}

/// A paper collection can't hold an Arena-only printing, so no toggle reaches
/// them.
#[tokio::test]
async fn digital_printings_never_surface() {
    let pool = seeded_with(variants(&[&[
        ("digital", serde_json::json!(true)),
        (
            "oracle_id",
            serde_json::json!("33333333-3333-4333-8333-333333333333"),
        ),
    ]]))
    .await;

    for opts in [
        Search::default(),
        Search {
            group_printings: false,
            ..Search::default()
        },
    ] {
        let hits = cards::search(&pool, "admiral", opts).await.unwrap();
        assert_eq!(hits.len(), 1, "only the paper printing");
        assert_eq!(hits[0].layout, "normal");
    }
}

/// An exact name match wins the tier.
#[tokio::test]
async fn an_exact_name_match_outranks_its_tier() {
    let pool = seeded_with(variants(&[&[
        ("layout", serde_json::json!("token")),
        ("name", serde_json::json!("Admiral")),
        (
            "oracle_id",
            serde_json::json!("44444444-4444-4444-8444-444444444444"),
        ),
    ]]))
    .await;

    let hits = cards::search(&pool, "Admiral", Search::default())
        .await
        .unwrap();
    assert_eq!(hits[0].name, "Admiral", "the token is named exactly that");
    assert_eq!(hits[0].layout, "token");
}

/// The repair the split buys: a reversible printing carries none of its own
/// gameplay data, and takes it from another printing of the same card.
#[tokio::test]
async fn a_reversible_printing_inherits_gameplay_data_from_a_normal_one() {
    // The fixture's Jinnie Fay is reversible-only; give it a normal printing.
    let pool = seeded_with(variants_of(
        1,
        &[&[
            ("layout", serde_json::json!("normal")),
            ("mana_cost", serde_json::json!("{R/G}{G}{G/W}")),
            ("cmc", serde_json::json!(3.0)),
            (
                "type_line",
                serde_json::json!("Legendary Creature — Elf Druid"),
            ),
            ("colors", serde_json::json!(["G", "R", "W"])),
        ]],
    ))
    .await;

    let jinnie = row(&pool, "Jinnie Fay").await;
    assert_eq!(jinnie.mana_cost.as_deref(), Some("{R/G}{G}{G/W}"));
    assert_eq!(jinnie.colors.as_deref(), Some("WRG"));

    // Both printings are still there, under one card.
    assert_eq!(cards::count(&pool).await.unwrap(), 2);
    let hits = cards::search(&pool, "Jinnie", Search::default())
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].printings, 2);
}

/// The same repair with the printings the other way round. The faceless one
/// ranks better, so it displaces what the first printing established and the
/// merge has to fold that back in.
#[tokio::test]
async fn gameplay_data_survives_a_better_ranked_faceless_printing() {
    let faceless: serde_json::Value =
        serde_json::from_str(CARDS.lines().nth(1).unwrap()).expect("fixture parses");

    let mut normal = faceless.clone();
    normal["id"] = serde_json::json!("00000000-0000-4000-8000-000000000000");
    normal["collector_number"] = serde_json::json!("v0");
    normal["layout"] = serde_json::json!("normal");
    normal["type_line"] = serde_json::json!("Legendary Creature — Elf Druid");
    normal["mana_cost"] = serde_json::json!("{R/G}{G}{G/W}");
    normal["cmc"] = serde_json::json!(3.0);

    // A booster expansion outranks the box set the fixture printing came from.
    let mut better = faceless;
    better["set_type"] = serde_json::json!("expansion");
    better["booster"] = serde_json::json!(true);

    let pool = seeded_with(format!("{normal}\n{better}\n")).await;

    let jinnie = row(&pool, "Jinnie Fay").await;
    assert_eq!(jinnie.mana_cost.as_deref(), Some("{R/G}{G}{G/W}"));
    assert_eq!(
        jinnie.type_line.as_deref(),
        Some("Legendary Creature — Elf Druid")
    );
    assert_eq!(cards::count(&pool).await.unwrap(), 2);
}

#[tokio::test]
async fn a_printing_carries_the_artwork_it_shows() {
    let (pool, _) = seeded().await;

    let (held,): (String,) = sqlx::query_as(
        "SELECT illustration_id FROM cards WHERE set_code = 'plst' AND collector_number = 'XLN-217'",
    )
    .fetch_one(&pool)
    .await
    .expect("the multicolor printing should be there");

    assert_eq!(held, "8590b2be-8a63-4221-a043-d6b40fd2bc91");
}

#[tokio::test]
async fn a_two_faced_printing_takes_the_artwork_of_its_front() {
    let (pool, _) = seeded().await;

    // Neither layout carries one at the top level, and a scanner is looking at
    // the face in front of it.
    let held: Vec<(String,)> = sqlx::query_as(
        "SELECT illustration_id FROM cards
         WHERE layout IN ('reversible_card', 'transform') ORDER BY layout",
    )
    .fetch_all(&pool)
    .await
    .expect("both layouts should be there");

    let held: Vec<&str> = held.iter().map(|(id,)| id.as_str()).collect();
    assert_eq!(
        held,
        [
            "6b8fb6bb-c0d1-4715-a4df-e4f4695c6130", // reversible_card
            "83559f92-ec25-4f3e-8f67-a66970c1e01e", // transform
        ]
    );
}

/// The file with one field renamed, which to a parser is a file that simply
/// does not carry it: every record still reads.
fn renamed(ndjson: &str, field: &str) -> String {
    ndjson
        .lines()
        .map(|line| {
            let mut card: serde_json::Value =
                serde_json::from_str(line).expect("fixture should parse");
            let object = card.as_object_mut().expect("a card is an object");
            if let Some(was) = object.remove(field) {
                object.insert(format!("{field}_2"), was);
            }
            card.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each of these is `Option` or defaulted, so losing one costs no record and
/// raises nothing. Without this the catalog ships with the column empty.
#[tokio::test]
async fn a_field_no_record_carries_refuses_the_sync() {
    for field in ["cmc", "finishes", "games", "legalities", "type_line"] {
        let pool = open_memory().await.unwrap();
        let error = cards::replace(&pool, &bulk("x"), &mut stream(renamed(CARDS, field)))
            .await
            .expect_err("a field nothing carries should be refused");

        assert!(
            matches!(&error, Error::ShapeSync { fields } if fields == field),
            "{field}: got {error:?}"
        );
        assert_eq!(cards::count(&pool).await.unwrap(), 0, "{field} was written");
    }
}

/// A field some records lack is Scryfall's business rather than ours.
#[tokio::test]
async fn a_field_one_record_still_carries_lands() {
    let pool = open_memory().await.unwrap();
    let kept = CARDS.lines().next().unwrap();
    let rest = renamed(
        &CARDS.lines().skip(1).collect::<Vec<_>>().join("\n"),
        "finishes",
    );

    let report = cards::replace(&pool, &bulk("x"), &mut stream(format!("{kept}\n{rest}")))
        .await
        .expect("one record carrying it is one too many to be a rename");

    assert_eq!(report.written, 4);
}

/// Losing the one field the schema insists on is loud already, which is why
/// the shape check does not answer for it.
#[tokio::test]
async fn a_printing_naming_no_oracle_is_refused_as_a_row() {
    let pool = open_memory().await.unwrap();
    let lines: Vec<&str> = CARDS.lines().collect();
    // The transform printing keeps its own, so the file still holds a card.
    let ndjson = format!(
        "{}\n{}\n{}",
        renamed(lines[0], "oracle_id"),
        lines[2],
        renamed(lines[3], "oracle_id"),
    );

    let report = cards::replace(&pool, &bulk("x"), &mut stream(ndjson))
        .await
        .expect("a short file is not judged by the share it lost");

    assert_eq!(report.written, 1);
    assert_eq!(report.skipped, 2);
}

/// One refusal naming both, rather than a release between them.
#[tokio::test]
async fn every_field_nothing_carries_is_named_at_once() {
    let pool = open_memory().await.unwrap();
    let gone = renamed(&renamed(CARDS, "games"), "finishes");

    let error = cards::replace(&pool, &bulk("x"), &mut stream(gone))
        .await
        .expect_err("two fields nothing carries should be refused");

    assert!(
        matches!(&error, Error::ShapeSync { fields } if fields == "finishes, games"),
        "got {error:?}"
    );
}

/// The ordinary printing of a card that also has a reversible one, which is
/// what the doubled name in the fixture is not — `docs/scryfall.md`.
fn plain(line: usize, keep: &str) -> serde_json::Value {
    let mut card: serde_json::Value =
        serde_json::from_str(CARDS.lines().nth(line).unwrap()).expect("fixture parses");
    card["id"] = serde_json::json!("00000000-0000-4000-8000-00000000000f");
    card["collector_number"] = serde_json::json!("v0");
    card["layout"] = serde_json::json!("normal");
    card["name"] = serde_json::json!(keep);
    card["type_line"] = serde_json::json!("Legendary Creature — Elf Druid");
    card["mana_cost"] = serde_json::json!("{R/G}{G}{G/W}");
    card["cmc"] = serde_json::json!(3.0);
    card
}

/// The two tie on every other count — one set, one day, one kind of release —
/// so without a rank that tells them apart the file's order decides the name.
/// Three of the eight cards this was found on are this shape.
#[tokio::test]
async fn a_card_is_not_named_after_the_printing_folded_back_on_itself() {
    let kept = "Jinnie Fay, Jetmir's Second";
    let faceless = CARDS.lines().nth(1).unwrap();
    let normal = plain(1, kept);

    for (what, ndjson) in [
        ("reversible first", format!("{faceless}\n{normal}\n")),
        ("reversible last", format!("{normal}\n{faceless}\n")),
    ] {
        let pool = seeded_with(ndjson).await;
        let held: (String,) = sqlx::query_as("SELECT name FROM oracle")
            .fetch_one(&pool)
            .await
            .expect("one card across the two printings");

        assert_eq!(held.0, kept, "{what}");
    }
}

/// The other five: a Secret Lair years newer than the only ordinary printing,
/// which the date alone would hand the card to whatever order it arrived in.
#[tokio::test]
async fn a_newer_reversible_printing_still_does_not_name_the_card() {
    let kept = "Jinnie Fay, Jetmir's Second";
    let faceless = CARDS.lines().nth(1).unwrap();
    let mut normal = plain(1, kept);
    normal["set"] = serde_json::json!("c19");
    normal["set_type"] = serde_json::json!("commander");
    normal["released_at"] = serde_json::json!("2019-08-23");

    let pool = seeded_with(format!("{faceless}\n{normal}\n")).await;
    let held: (String,) = sqlx::query_as("SELECT name FROM oracle")
        .fetch_one(&pool)
        .await
        .expect("one card across the two printings");

    assert_eq!(held.0, kept);
}

/// Ungrouped, a card's printings come back as the artifact runs them, so the
/// first row is the one grouping would have shown.
#[tokio::test]
async fn ungrouped_printings_follow_the_artifact() {
    let pool = seeded_with(FOIL_TWIN.to_owned()).await;

    let hits = cards::search(
        &pool,
        "tower",
        Search {
            group_printings: false,
            ..Search::default()
        },
    )
    .await
    .unwrap();

    let numbers: Vec<&str> = hits
        .iter()
        .map(|hit| hit.collector_number.as_str())
        .collect();
    assert_eq!(numbers, ["329", "329\u{2605}"]);
}
