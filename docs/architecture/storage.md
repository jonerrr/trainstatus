# How the backend stores a run

Three questions explain most of the design.

| Question                                | Where the answer comes from                                                                                                                                                            |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| What is running right now?              | The last successful poll for that source, held in memory. A failed poll leaves it alone. A successful empty poll clears it.                                                            |
| What can we show for an earlier time?   | The latest retained calls for each run, combined with observations near the requested time. Later corrections can change the answer.                                                   |
| What did the provider actually send us? | Only the optional [recording spool](../capture-and-benchmarks.md#integrated-runtime-capture) can replay provider inputs. The operations journal holds accepted changes and gets reset. |

The unit of history is a **run**, one scheduled trip on one service date. M15 is a route. A bus can drive many runs on that route, and another bus can take over a run. A **visit** is one call at a stop, identified by its sequence so a loop can visit the same stop twice. A **sample** is one linked vehicle report at one observation time. It may have status without coordinates.

## From a poll to a durable answer

Each source has a single operations writer. Follow [SourceWriter::handle_commit](../../backend/src/operations/owner.rs) from top to bottom. The writer prepares two different outputs from the same input.

- The **accepted poll** contains changes to retained runs, visits, positions and samples. It can reference existing archive records and newly sealed sample pages.
- The **source snapshot** contains current membership, including unchanged entities seen again, and the static network revision used to interpret them. A run omitted by the provider disappears from this snapshot even if none of its retained records changed.

```mermaid
sequenceDiagram
    participant P as Poller
    participant W as Source writer
    participant D as SSD
    participant L as Live readers
    P->>W: CollectedSnapshot and pinned revision
    W->>W: Validate and reconcile with retained state
    opt Archived run or new immutable data
        W->>D: Read baseline or store referenced blocks
    end
    W->>D: Append AcceptedPoll to journal and sync
    D-->>W: Durable
    W->>W: Apply changes to hot state
    W->>L: Publish SourceSnapshot
    W-->>P: Acknowledge poll
    opt Checkpoint due
        W->>D: Archive eligible runs and publish checkpoint
        W->>D: Reset journal, then collect unused blocks
    end
```

The journal is a **write-ahead log (WAL)**. Once the append is durable, a restart can apply the changes even if the process died before replying. Acknowledgement means live passengers can see the commit. It does not wait for the map worker to finish or for a checkpoint. The writer finishes due maintenance before taking its next request.

[Preparation and replay](../../backend/src/operations/native_poll.rs) validate the same typed changes. A cancelled request cannot interrupt a commit already dispatched to the writer. The writer holds the hot write lock only for in-memory changes. Historical readers can keep using their selected records during filesystem work.

## Find the files

Browse the [small checked-in example](../../backend/tests/fixtures/golden_store/) in a file tree. It contains two roots, `data` and `archive`. The live server also creates lock files and may create additional directories. Paths below are relative to `TRAINSTATUS_DATA_DIR` unless marked otherwise.

| Path                                                                | What to look for                                                                                                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `.storage.lock`                                                     | [Storage::open](../../backend/src/storage/store.rs) holds an exclusive lock until the last handle drops. After acquiring it and before recovery, startup removes abandoned `.trst-part` temp files (leading `.`, non-empty target, numeric `<pid>-<sequence>` suffix) from owner trees (`network`, `operations`, `alerts`, `trajectory`, `native`) without following symlinks or deleting unrelated `.part` files. |
| `network/current.trst`, `network/blobs/`                            | The published set of static source revisions and the sections they reference. Catalog JSON is rebuilt in memory.                                                                                                                                                                                                                                                                                                   |
| `network/shapes/<source>/index.trst` and adjacent `.trsb` files     | Immutable geometry. An accepted run keeps its exact asset even if the provider reuses a shape name.                                                                                                                                                                                                                                                                                                                |
| `operations/<source>/journal`                                       | Recent accepted changes, ordered by generation and sequence.                                                                                                                                                                                                                                                                                                                                                       |
| `operations/<source>/checkpoint/manifest.trst`                      | Where to resume. References active passenger records, latest positions, sample roots, the archive sequence and the journal watermark.                                                                                                                                                                                                                                                                              |
| `operations/<source>/archive/manifest.trst`                         | Where retired runs live. Each service date has a local tree or a reference to a cold day. This directory exists independently of the optional archive setting.                                                                                                                                                                                                                                                     |
| `operations/<source>/blocks/*.trsb`                                 | Shared immutable records referenced by checkpoints, archive trees and sample indexes.                                                                                                                                                                                                                                                                                                                              |
| `alerts/<source>/manifest.trst`, `alerts/<source>/blocks/`          | Current notices and indexed [effective windows](backend.md#alerts). Alerts replace a manifest directly and have no operations journal.                                                                                                                                                                                                                                                                             |
| `trajectory/<source>/<key>`                                         | Render geometry saved for historical shape requests. This key describes the path sent to the browser, which can join multiple static assets.                                                                                                                                                                                                                                                                       |
| **Separate root** `TRAINSTATUS_ARCHIVE_DIR/native/<source>/<date>/` | One immutable day with its own `manifest.trst` and `blocks/`. Optional until a day has moved.                                                                                                                                                                                                                                                                                                                      |

### How a pointer leads to a sample

A **manifest** is a small published record that tells readers which immutable records belong to the current version. A `.trst` file holds a typed record. A `.trsb` block packs independently compressed records. A `RecordRef` names a block by content ID and a slot inside it. The block directory gives the byte offset and length of that slot.

```mermaid
flowchart TD
    A[Archive manifest] --> B[Service date]
    B --> C[Run index ordered by RunId]
    C --> D[Head for the selected run]
    D --> E[Passenger record]
    D --> F[SampleRoot]
    E --> G[Metadata, ordered visits, shape bindings]
    F --> H[Time index]
    H --> I[Earlier page]
    H --> J[Page containing the requested time]
    K[Checkpoint manifest] -->|active runs| L[Passenger records and sample roots]
    K --> M[Latest vehicle positions]
```

The two indexes answer different questions. The [archive tree](../../backend/src/operations/archive.rs) finds a run or rules out subtrees by call time. The [sample tree](../../backend/src/operations/samples.rs) finds observations by timestamp. Both use up to 64 children per node. A sparse change writes a new path and reuses untouched records. When more than half the children change, the archive writer also repacks siblings to avoid keeping large blocks for a few old slots.

Samples start in a small in-memory tail backed by the journal. A full page holds 256 samples. A checkpoint or retirement can seal a shorter page; prepared seals retain the bounded remainder so an uncertain checkpoint cannot lose later tail points during replay. Columnar pages store scaled delta timestamps, delta+ZigZag+varint fixed-point `i32` (`1e-7` degree) coordinates, optional XOR byte-transposed `f32` bearing planes (`OptF32Column`), and dictionary+RLE columns for `vehicle_id`, `stop_id` and source-specific telemetry (`passengers`/`capacity`/crowding, `deviation`, `occupancy_status`, `status`, `phase`, `assigned`). Anchor queries decode only timestamp and coordinate columns, skipping telemetry columns and `point: None` samples. Validating a sealed sample root reads its immediate index node and verifies its summary; descendant nodes and sample pages remain lazy. Domain status values serialize as strings, while native persisted sample payloads use explicit compact codecs.

Historical service and trajectory queries prune the head tree by call time. Immutable `(block, slot)` references key a decoded-node cache shared by the source's SSD archive and all its cold days (48 MiB estimated weight per source). Route and time checks precede passenger decoding, and each eligible archive head supplies both the passenger record and its sample root in the same pass. Passenger reads load full observation anchors; trajectory reads load GPS anchors instead, resolving route/stop descriptions directly from `NetworkIndex` (including `RetiredNetworkIndex`) and geometry from SSD `ShapeAssets`. A new root needs no cache invalidation and can reuse unchanged nodes. Point lookups, archive updates, verification and garbage collection bypass this query cache.

Container format versions are `CODEC_FORMAT_VERSION = 1` (codec/block envelope) and `JOURNAL_FORMAT_VERSION = 1` (frames store zstd-compressed CBOR payloads), separate from per-owner `schema_version = 1` validated on `NetworkPublication`, `ShapeIndexFile`, `ArchiveManifest`, `SourceCheckpointMeta`, `AcceptedPoll`, and alerts `SourceManifest`. Typed CBOR/zstd records have declared-size bounds and checksums; typed block batches reuse one zstd compressor and pack independent frames incrementally, so readers can fetch individual records by position. The operations archive manifest requires a cold partition index even when empty; earlier manifests without that field cannot be opened. Unknown container or owner schema versions and old experimental formats fail closed rather than silently migrating or wiping data, and require offline conversion of a copy.

For the byte layout, see [format limits](../../backend/src/storage/format.rs), [CBOR and zstd encoding](../../backend/src/storage/codec.rs), [block packing](../../backend/src/storage/blocks.rs) and [atomic replacement](../../backend/src/storage/sync.rs). The publisher writes and syncs a sibling temporary file, renames it, then syncs the parent directory. An immutable block becomes useful when a published root or a recoverable journal frame references it.

## What moves and when

```mermaid
flowchart TD
    P[Accepted run] --> H[Hot state in memory]
    H -->|Checkpoint and retirement criteria met| S[SSD archive partition]
    S -->|Later trip or linked sample| H
    S -->|Old enough and inactive| V[Copy and verify cold day]
    V -->|Root changed or date active again| S
    V -->|Writer accepts handoff| C[Cold day owns the date]
    C -->|Later updates for that date| X[Log and discard]
```

1. **Checkpoint.** After a successful commit, the writer checks whether there is no previous checkpoint, 64 frames have accumulated, or the previous checkpoint is over an hour old. These checks are driven by commits. An idle source does not checkpoint on a timer.
2. **Retirement.** During maintenance, a run can leave memory when its trip update is at least two hours old and its last departure is no later than now, or it is that old and has no calls. Omission from one poll alone is insufficient. The [retirement predicate](../../backend/src/operations/native_state.rs) uses trip metadata, separate from sample time.
3. **Reopening.** A new update can bring an SSD run back into memory. The journal references the exact archived baseline so replay does not depend on whichever version is current later. While both versions exist, the hot run wins, even when a filter excludes it.
4. **Cold handoff.** With an archive configured, hourly maintenance considers inactive dates once they reach the retention age. Archive maintenance continues past individual day errors (returning the first error at the end) and checks for shutdown between days. The [cold store](../../backend/src/operations/cold.rs) copies and verifies the day while the writer continues. The writer checks the date is still inactive, maintenance has no pending failures and the SSD root still matches. Replacing the SSD archive manifest transfers ownership. A copied directory alone changes no reads.

Without cold storage, history stays on SSD. Neither tier thins samples or expires history by age. See [backend configuration](../../backend/README.md#config) for `TRAINSTATUS_ARCHIVE_DIR`, `TRAINSTATUS_HOT_RETENTION_DAYS` and `TRAINSTATUS_COLD_CACHE_OPEN`. Plan for continued growth on both volumes, including retained geometry on SSD.

## Read a historical window

Suppose the M15 has calls at 11:58, 12:10 and 12:20. A query for noon selects the run because at least one arrival or departure falls in **[12:00, 16:00]**. It returns all three calls, including 11:58. If a later update moves the 12:10 prediction to 12:12, a new read can show 12:12.

```mermaid
flowchart TD
    Q[Service request] --> T{at supplied?}
    T -->|No| L[Last live snapshot in memory]
    T -->|Yes| H[Pin hot runs and archive view]
    H --> A[Find hot matches and remember all resident IDs]
    H --> B[Search SSD and overlapping cold days]
    A --> M[Merge with hot IDs taking precedence]
    B --> M
    M --> R[Return all visits of matching runs]
    M --> O[Find latest observation at or before query time]
    R --> E[Encode passenger service]
    O --> E
```

[OperationsOwner::load_window](../../backend/src/operations/owner.rs) selects days by call bounds, so a midnight query can span two partitions. A query window and an agency service date are different things.

For a noon query, the observation window is **[11:55, 12:00]**. Suppose 11:57 has GPS, 11:59 has only occupancy, and 12:01 has GPS. Passenger status uses 11:59. Historical trajectory input uses 11:57, subject to the [motion rules](trajectories.md#limits). Neither sees 12:01. The [samples endpoint](../../backend/src/api/trips.rs) can instead read the entire series by run ID and partition date, or an inclusive interval with both `start` and `end`.

## Restart and failure boundaries

A **watermark** is the last journal record included in the [checkpoint](../../backend/src/operations/checkpoint.rs). For example, a checkpoint through generation 4, sequence 63 already includes all 64 frames numbered 0–63. Even if the old journal is still present, replay skips those frames. After reset, the next record is generation 5, sequence 0.

| Where the process stops                                    | What [open_source_writer](../../backend/src/operations/owner.rs) can recover                                                                               |
| ---------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Before a complete frame is durable                         | A recoverable torn tail is truncated. Earlier valid frames remain.                                                                                         |
| After journal sync, before live publication                | Replay applies the frame above the watermark.                                                                                                              |
| After the archive advances, before the checkpoint advances | The previous checkpoint and remaining journal can reconstruct hot state. Hot records shadow archived copies.                                               |
| After checkpoint publication, before journal reset         | Skip covered frames and finish resetting the journal.                                                                                                      |
| After reset                                                | Load the checkpoint and replay later frames in the new generation. A missing checkpoint after reset or an archive older than the checkpoint stops startup. |

Recovery restores retained data. Live service still returns `503` until a successful poll, and live motion waits for derivation. Readiness checks storage and worker health independently of provider freshness.

- [Journal recovery](../../backend/src/storage/journal.rs) can truncate a final failed checksum (or incomplete/zero-filled tail) if no later sealed header survives. Corruption before a later sealed header stops recovery. Read-only journal replay rejects torn tails strictly. An uncertain append or reset poisons the writer until reopen.
- After 12 consecutive maintenance failures or 256 frames without a checkpoint, the writer must complete maintenance before accepting more polls.
- Garbage collection runs after checkpoint publication and journal reset. It traces current and reader-held roots, keeping a whole block while any slot remains reachable. An unchanged archive partition can reuse its last complete trace. Failed collection logs a warning and retries at a later checkpoint.
- For backup, stop the writer and copy the **complete data root and its dedicated archive together**. Restore to separate stopped roots. **Use an empty archive directory for a fresh data root.** With both locks held, first startup writes a UUID to `operations/archive-id` on the SSD, then to `native/archive-id` in the archive. An interruption between writes can resume against the empty archive. Startup rejects a different owner or unmarked existing history before cleaning up the archive or writing day files. The ID identifies the pair, so restoring an older copy of just one side can still cause data loss. Startup checks each source's newest cold manifest against the SSD reference, which leaves older days to be checked when read. Verify representative old and recent reads before serving. Checksums detect damage but cannot replace missing bytes.
- [storage_golden.rs](../../backend/tests/suite/storage_golden.rs) checks that the minimal checked-in store under [golden_store/](../../backend/tests/fixtures/golden_store/) still opens and reads across all owners.

See [configuration](../../backend/README.md#config) and [recovery tests](../../backend/src/operations/tests/maintenance.rs). Run `mise run smoke` from the repository root to exercise process termination and recovery on disposable data.

## What takes up space?

The [checked-in 24-hour benchmark](../../backend/benches/baselines/2e215820/24h.json) measured **337.1 MB** of logical files across all three sources. This single replay used commit `2e215820` with trajectories disabled. It illustrates the distribution at a single point between checkpoints. It cannot predict daily growth or current production capacity.

```mermaid
pie showData
    title Logical store size in decimal MB
    "Operations blocks" : 246.4
    "Operations journals" : 54.1
    "Network" : 34.1
    "Other files" : 2.6
```

The slices group `result.store_bytes_by_path` across sources and round independently. Other files include alerts and operations manifests. The small archive manifest points into the shared blocks, which account for about 73% of the total. Counting those blocks again as archive bytes would double-count data. Journal size fluctuates as checkpoints reset it.
