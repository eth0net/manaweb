// Every variant with a source interpolates it. The weekly refresh runs
// unattended and logs `Display`, so a label alone is a failure nobody can act
// on: which constraint, which card, which errno.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("applying migrations failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("reading the card stream failed: {0}")]
    Scryfall(#[from] manaweb_scryfall::Error),

    /// A full replace that wrote nothing would empty the catalog, so the
    /// transaction rolls back instead.
    #[error("the card stream yielded no usable cards, so nothing was replaced")]
    EmptySync,

    /// Too much of the file was unreadable to take it for the file it claims
    /// to be.
    #[error(
        "the card stream skipped {skipped} of {read} records, so nothing was replaced: \
         Scryfall has changed something the cache cannot read"
    )]
    SkippedSync { skipped: i64, read: i64 },

    /// A cache this much smaller than the last is one to look at before
    /// publishing rather than after.
    #[error(
        "the sync held {written} {what} against {before} last time, so nothing \
         was replaced: sync again once the feed is what it should be"
    )]
    ShrunkSync {
        written: i64,
        before: i64,
        what: &'static str,
    },

    /// Fields every record carries that no record carried. Nothing fails to
    /// parse, so this is the only thing that would have said so.
    #[error(
        "no record in the card stream carried {fields}, so nothing was replaced: \
         Scryfall has renamed or dropped a field the cache reads"
    )]
    ShapeSync { fields: String },

    #[error("reading an mtgjson table failed: {0}")]
    Mtgjson(#[from] manaweb_mtgjson::Error),

    /// Rows naming something no table carries: printings where an MTGJSON
    /// sync ran before the Scryfall one it resolves against, lists or
    /// products where the build itself is short.
    #[error(
        "{missing} of {read} {what} reach nothing, so nothing was replaced: \
         sync Scryfall first, and read the build if that was not it"
    )]
    MissingRows {
        missing: i64,
        read: i64,
        what: &'static str,
    },

    #[error("serializing the catalog failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("writing the catalog failed: {0}")]
    Io(#[from] std::io::Error),

    /// No sync yet, or one from before a migration this build carries.
    #[error("the cache holds no sync this build can export")]
    EmptyCatalog,

    /// The client walks the printings file in runs of `printings` per card, so
    /// a disagreement would shift every card after the first bad one.
    #[error("cards claim {claimed} printings but {written} were written")]
    CatalogRuns { claimed: usize, written: usize },

    /// Written at sync, so a printing without it means the cache predates the
    /// column and nothing has refreshed it since.
    #[error("a printing has no export order, so the cache wants re-syncing")]
    CatalogOrder,

    /// The index numbers artworks in a 32-bit column, which four billion of
    /// them would not fit.
    #[error("more artworks than the index can number")]
    CatalogArtworks,
}
