---------------------------- MODULE IngestSync ----------------------------
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    MaxLines,               \* Maximum complete lines appended to the log file
    MaxTime,                \* Bounded logical clock ticks
    BatchSize,              \* Models BATCH_COMMIT_SIZE (e.g. 1 or 2)
    RacyWindow,             \* Models RACY_SYNC_WINDOW_MS (e.g. 1)
    CheckOffsetInFastPath   \* FALSE = original code bug, TRUE = fixed code

VARIABLES
    fileLines,      \* Sequence of event IDs (complete '\n'-terminated lines)
    hasPartial,     \* TRUE if an incomplete line without '\n' sits at EOF
    fileEpoch,      \* Incremented on file rotation/truncation (models head/tail SHA change)
    fileMtime,      \* Logical mtime of file
    clock,          \* Logical wall clock
    nextEventId,    \* Monotonic event ID generator
    dbEvents,       \* Set of persisted event IDs in SQLite (INSERT OR IGNORE)
    cursor,         \* Record representing ingest_cursors row
    syncState,      \* "idle" | "reading"
    snapSize,       \* Discovered file_size snapshot at start of sync
    snapMtime,      \* Discovered file_mtime_ms snapshot at start of sync
    snapEpoch,      \* File epoch when sync opened the file
    readOffset,     \* Current byte/line offset during sync_single_file
    pending         \* Uncommitted events buffered in current batch

vars == <<fileLines, hasPartial, fileEpoch, fileMtime, clock, nextEventId,
          dbEvents, cursor, syncState, snapSize, snapMtime, snapEpoch,
          readOffset, pending>>

FileTotalSize == Len(fileLines) + (IF hasPartial THEN 1 ELSE 0)

Range(seq) == { seq[i] : i \in 1..Len(seq) }

NullCursor == [exists |-> FALSE, offset |-> 0, fileSize |-> 0, mtime |-> -1, epoch |-> 0]

Init ==
    /\ fileLines = <<>>
    /\ hasPartial = FALSE
    /\ fileEpoch = 1
    /\ fileMtime = 0
    /\ clock = 0
    /\ nextEventId = 1
    /\ dbEvents = {}
    /\ cursor = NullCursor
    /\ syncState = "idle"
    /\ snapSize = 0
    /\ snapMtime = 0
    /\ snapEpoch = 1
    /\ readOffset = 0
    /\ pending = {}

\* Advance logical clock (models time passing beyond RACY_SYNC_WINDOW_MS)
Tick ==
    /\ clock < MaxTime
    /\ clock' = clock + 1
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, nextEventId,
                   dbEvents, cursor, syncState, snapSize, snapMtime, snapEpoch,
                   readOffset, pending>>

\* External IDE writer appends a complete JSONL line (finishing any partial tail)
WriterAppendLine ==
    /\ Len(fileLines) < MaxLines
    /\ fileLines' = Append(fileLines, nextEventId)
    /\ hasPartial' = FALSE
    /\ nextEventId' = nextEventId + 1
    /\ fileMtime' = clock
    /\ UNCHANGED <<fileEpoch, clock, dbEvents, cursor, syncState,
                   snapSize, snapMtime, snapEpoch, readOffset, pending>>

\* External IDE writer begins writing an incomplete line without '\n'
WriterStartPartial ==
    /\ ~hasPartial
    /\ Len(fileLines) < MaxLines
    /\ hasPartial' = TRUE
    /\ fileMtime' = clock
    /\ UNCHANGED <<fileLines, fileEpoch, clock, nextEventId, dbEvents, cursor,
                   syncState, snapSize, snapMtime, snapEpoch, readOffset, pending>>

\* External writer truncates/rotates the log file (changes head/tail fingerprint)
WriterRotate ==
    /\ syncState = "idle"
    /\ Len(fileLines) > 0
    /\ fileEpoch < 2
    /\ fileLines' = <<>>
    /\ hasPartial' = FALSE
    /\ fileEpoch' = fileEpoch + 1
    /\ fileMtime' = clock
    /\ UNCHANGED <<clock, nextEventId, dbEvents, cursor, syncState,
                   snapSize, snapMtime, snapEpoch, readOffset, pending>>

\* Fast-path skip predicate from sync_all (src/ingest/mod.rs)
FastPathSkips ==
    /\ cursor.exists
    /\ cursor.mtime >= 0
    /\ cursor.mtime = fileMtime
    /\ cursor.fileSize = FileTotalSize
    /\ (CheckOffsetInFastPath => cursor.offset = FileTotalSize)

\* can_resume_cursor predicate (checks offset <= file_size and head/tail SHA epoch)
CanResume ==
    /\ cursor.exists
    /\ cursor.offset > 0
    /\ cursor.offset <= Len(fileLines)
    /\ cursor.epoch = fileEpoch

\* Start syncing a file (models sync_all -> sync_single_file entry)
StartSync ==
    /\ syncState = "idle"
    /\ ~FastPathSkips
    /\ LET startOff == IF CanResume THEN cursor.offset ELSE 0
       IN /\ syncState' = "reading"
          /\ snapSize' = FileTotalSize
          /\ snapMtime' = fileMtime
          /\ snapEpoch' = fileEpoch
          /\ readOffset' = startOff
          /\ pending' = {}
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, dbEvents, cursor>>

\* Read next complete line into pending batch
ReadNextLine ==
    /\ syncState = "reading"
    /\ snapEpoch = fileEpoch
    /\ readOffset < Len(fileLines)
    /\ Cardinality(pending) < BatchSize
    /\ readOffset' = readOffset + 1
    /\ pending' = pending \union { fileLines[readOffset + 1] }
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, dbEvents, cursor, syncState, snapSize,
                   snapMtime, snapEpoch>>

\* Helper: build_cursor_record (models RACY_SYNC_WINDOW_MS sentinel)
BuildCursor(off, size, mtime, ep) ==
    [ exists   |-> TRUE,
      offset   |-> off,
      fileSize |-> size,
      mtime    |-> IF (clock - mtime) <= RacyWindow THEN -1 ELSE mtime,
      epoch    |-> ep ]

\* Mid-file batch commit (models pending_events.len() >= BATCH_COMMIT_SIZE)
CommitBatchAndContinue ==
    /\ syncState = "reading"
    /\ Cardinality(pending) >= BatchSize
    /\ dbEvents' = dbEvents \union pending
    /\ cursor' = BuildCursor(readOffset, snapSize, snapMtime, snapEpoch)
    /\ pending' = {}
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, syncState, snapSize, snapMtime, snapEpoch,
                   readOffset>>

\* Mid-file batch commit followed by budget expiry (stopped_by_budget = true) OR process crash
CommitBatchAndStopByBudget ==
    /\ syncState = "reading"
    /\ Cardinality(pending) >= BatchSize
    /\ dbEvents' = dbEvents \union pending
    /\ cursor' = BuildCursor(readOffset, snapSize, snapMtime, snapEpoch)
    /\ pending' = {}
    /\ syncState' = "idle"
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, snapSize, snapMtime, snapEpoch, readOffset>>

\* Crash before committing pending batch (SQLite tx rolls back / never commits)
CrashMidSync ==
    /\ syncState = "reading"
    /\ syncState' = "idle"
    /\ pending' = {}
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, dbEvents, cursor, snapSize, snapMtime,
                   snapEpoch, readOffset>>

\* Finish reading file (EOF or partial line without '\n') and commit final batch + cursor
FinishSync ==
    /\ syncState = "reading"
    /\ (readOffset = Len(fileLines) \/ snapEpoch /= fileEpoch)
    /\ dbEvents' = dbEvents \union pending
    /\ cursor' = BuildCursor(readOffset, snapSize, snapMtime, snapEpoch)
    /\ pending' = {}
    /\ syncState' = "idle"
    /\ UNCHANGED <<fileLines, hasPartial, fileEpoch, fileMtime, clock,
                   nextEventId, snapSize, snapMtime, snapEpoch, readOffset>>

Next ==
    \/ Tick
    \/ WriterAppendLine
    \/ WriterStartPartial
    \/ WriterRotate
    \/ StartSync
    \/ ReadNextLine
    \/ CommitBatchAndContinue
    \/ CommitBatchAndStopByBudget
    \/ CrashMidSync
    \/ FinishSync

Spec == Init /\ [][Next]_vars

\* ---- SAFETY INVARIANTS ----

\* 1. Database never contains phantom events beyond what was produced.
NoPhantomEvents ==
    \A e \in dbEvents : e >= 1 /\ e < nextEventId

\* 2. CRITICAL INVARIANT: If sync_all fast-path decides to SKIP the file,
\*    then every complete line currently in the file MUST already be persisted in DB.
\*    Violation means events are permanently stranded until the file is modified again!
NoSilentSkipWithUnreadEvents ==
    (syncState = "idle" /\ FastPathSkips) => (Range(fileLines) \subseteq dbEvents)

\* 3. Cursor offset never exceeds the recorded fileSize snapshot when valid.
CursorOffsetWithinSnapshot ==
    (cursor.exists /\ cursor.epoch = fileEpoch) => (cursor.offset <= Len(fileLines))

=============================================================================
