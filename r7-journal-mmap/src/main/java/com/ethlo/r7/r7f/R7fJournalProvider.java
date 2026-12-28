package com.ethlo.r7.r7f;

import java.io.IOException;
import java.io.UncheckedIOException;
import java.lang.foreign.Arena;
import java.lang.foreign.MemorySegment;
import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.nio.file.StandardOpenOption;
import java.time.Duration;
import java.util.Set;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;
import java.util.stream.Stream;

import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

import com.ethlo.r7.journal.api.JournalNotStoppedException;

public class R7fJournalProvider implements AutoCloseable
{
    private static final Logger log = LoggerFactory.getLogger(R7fJournalProvider.class);

    /**
     * A segment has to hold the preamble plus at least one entry to be of any use.
     * <p>
     * Public so that configuration validation can refuse a bad value with a message naming the
     * field, rather than leaving this constructor to throw during startup. The two must agree,
     * so they share the constant rather than each carrying their own copy of the number.
     */
    public static final long MIN_SEGMENT_SIZE = 64L * 1024L;

    /**
     * Segments are cut into blocks (design/journal-format.md 3.1), so a segment's size must be a whole number
     * of them. Public for the same reason as {@link #MIN_SEGMENT_SIZE}.
     */
    public static final long SEGMENT_SIZE_MULTIPLE = R7fConstants.DEFAULT_BLOCK_SIZE;

    /**
     * Downstream readers address segment offsets with ints, so a segment cannot be larger than
     * an int can address: the largest whole number of blocks below that. Public for the same
     * reason as {@link #MIN_SEGMENT_SIZE}.
     */
    /**
     * zstd levels the journal accepts (design/journal-format.md 4.4). Above 19 zstd needs far more memory per
     * context for little gain on records this small. Public for configuration validation.
     */
    public static final int MIN_COMPRESSION_LEVEL = 1;
    public static final int MAX_COMPRESSION_LEVEL = 19;

    public static final long MAX_SEGMENT_SIZE = Integer.MAX_VALUE / SEGMENT_SIZE_MULTIPLE * SEGMENT_SIZE_MULTIPLE;

    /**
     * Extension of the per-shard sequence high-water marker. Deliberately not one of the
     * journal extensions, so the tailer's file filter passes over it.
     */
    private static final String SEQUENCE_MARKER_EXTENSION = ".seq";

    /**
     * How many consecutive warm-up failures are treated as transient before the warmer gives
     * up and hands the cause to whoever is waiting. At one second apart this tolerates a few
     * seconds of a blip without letting a permanent fault hang the gateway silently.
     */
    private static final int MAX_CONSECUTIVE_WARMUP_FAILURES = 5;

    /**
     * How long a caller waits between checks for a warmer that has stopped. Short enough that
     * a permanent failure surfaces promptly, long enough to cost nothing while segments are
     * arriving normally — in the healthy case the very first poll succeeds.
     */
    private static final long WARMUP_POLL_MILLIS = 250L;

    private final Path tempDir;
    private final int shardId;
    private final long segmentSizeBytes;

    /**
     * Monotonic per-shard segment counter, written into each segment's preamble and into
     * the file name. Seeded from the highest sequence already on disk, because the tailer
     * keys segments by shard and sequence: a counter that restarted at zero on every boot
     * would give a new segment the same key as a retained one, and the tailer would
     * silently read only one of them.
     */
    private final AtomicLong segmentSequence;

    /**
     * Where the high-water mark for {@link #segmentSequence} is kept.
     * <p>
     * Seeding from the segments on disk is not enough on its own: retention deletes them
     * once the tailer has read them, and a shard drained to empty would then start over at
     * one. The tailer keys segments by (shard, sequence) and keeps checkpoints under that
     * key, so a reused sequence can have a brand-new segment resumed at a dead one's
     * offset. This file is what makes the counter monotonic across a restart that finds no
     * segments at all.
     * <p>
     * This one <em>is</em> fsynced, unlike everything else here, and the paragraph above is
     * why: the claim that losing it "degrades to seeding from the segments on disk" is only
     * true while segments are still there to seed from, and the case this file exists for is
     * precisely the one where they are not. A marker that rolls back after a power loss while
     * a tailer checkpoint survives hands a new segment a key the checkpoint already answers
     * for, and that segment is resumed at a dead one's offset — skipped, or marked read and
     * deleted unread.
     * <p>
     * The no-fsync design is about the write path, where a sync per entry would cost
     * everything. This is one small write per segment rotation, and what it buys is the
     * uniqueness of segment identity. Different trade, different answer.
     */
    private final Path sequenceMarkerPath;

    /**
     * How many warmed segments may wait ahead of the writer.
     * <p>
     * This was a {@link java.util.concurrent.SynchronousQueue}, which has no capacity at all:
     * the warmer created a segment, blocked handing it over, and only then began the next one.
     * Creating a segment starts with {@link #persistSequence}, which fsyncs the marker and its
     * parent directory, and under sustained journal writes that occasionally takes seconds. With
     * no cushion, every such moment landed on the writer — and it lands inside
     * {@code R7fJournal.writeEntry}'s monitor, so one thread waiting parks all of them.
     * <p>
     * A queue lets the warmer run ahead while the writer is busy with the segment it already
     * has. It absorbs slowness that is <em>bursty</em>, which is what was measured: the wait is
     * zero at the median and seconds at the extreme. It is not a fix for creation being slower
     * than segments fill on average — nothing here could be — and if that happens the cushion
     * drains and the stalls return, which is what the wait log below is for.
     */
    private static final int WARMED_SEGMENT_DEPTH = 4;

    /**
     * Waits longer than this for a segment are logged. Normal is under a millisecond, so
     * anything at this scale means the writer was blocked on segment creation, which is
     * invisible from the outside — it looks like the gateway simply stopped.
     */
    private static final long SLOW_SEGMENT_WAIT_WARN_MILLIS = 100L;

    private final BlockingQueue<WarmedSegment> pool = new ArrayBlockingQueue<>(WARMED_SEGMENT_DEPTH);
    private final Thread warmerThread;

    /**
     * Set once by the warmer when it stops trying, and read by every waiting caller. Terminal
     * on purpose: a gateway that cannot write its journal needs an operator, and silently
     * resuming after dropping requests is worse than staying down with a reason.
     */
    private volatile Exception warmupFailure;
    private final boolean preFault;
    private final int compressionLevel;
    private volatile boolean running = true;

    /**
     * Opens this shard's {@link CommitSignal}, for the journal writing it.
     */
    CommitSignal openCommitSignal()
    {
        return CommitSignal.open(tempDir, shardId);
    }

    /** The shard this provider's segments belong to, for logs and health. */
    int getShardId()
    {
        return shardId;
    }

    /**
     * An uncompressed journal.
     */
    public R7fJournalProvider(Path tempDir, int shardId, long segmentSizeBytes, boolean preFault)
    {
        this(tempDir, shardId, segmentSizeBytes, preFault, 0);
    }

    /**
     * @param compressionLevel zstd level for the journal's segments (design/journal-format.md 4.4), or 0 for
     *                         none. Where zstd's native library cannot be loaded the journal is
     *                         written uncompressed, with a warning, rather than not at all.
     */
    public R7fJournalProvider(Path tempDir, int shardId, long segmentSizeBytes, boolean preFault, int compressionLevel)
    {
        if (compressionLevel != 0 && (compressionLevel < MIN_COMPRESSION_LEVEL || compressionLevel > MAX_COMPRESSION_LEVEL))
        {
            throw new IllegalArgumentException("compressionLevel must be 0 or from " + MIN_COMPRESSION_LEVEL
                    + " to " + MAX_COMPRESSION_LEVEL + ", got " + compressionLevel);
        }
        if (segmentSizeBytes < MIN_SEGMENT_SIZE)
        {
            throw new IllegalArgumentException("segmentSizeBytes must be at least " + MIN_SEGMENT_SIZE
                    + " bytes, got " + segmentSizeBytes);
        }
        if (segmentSizeBytes > MAX_SEGMENT_SIZE)
        {
            // Downstream readers (the tailer and the compressor) address segments with
            // int offsets, so refuse here rather than fail obscurely much later.
            throw new IllegalArgumentException("segmentSizeBytes must not exceed " + MAX_SEGMENT_SIZE
                    + " bytes, got " + segmentSizeBytes);
        }
        if (segmentSizeBytes % SEGMENT_SIZE_MULTIPLE != 0)
        {
            throw new IllegalArgumentException("segmentSizeBytes must be a multiple of the "
                    + SEGMENT_SIZE_MULTIPLE + " byte block size, got " + segmentSizeBytes);
        }

        this.tempDir = tempDir;
        this.shardId = shardId;
        this.compressionLevel = compressionLevel > 0 && !zstdAvailable(shardId) ? 0 : compressionLevel;
        this.segmentSizeBytes = segmentSizeBytes;
this.sequenceMarkerPath = java.util.Objects.requireNonNull(tempDir, "tempDir").resolve("shard-" + shardId + SEQUENCE_MARKER_EXTENSION);
        // Whichever is higher: the marker can lag if a write of it failed, and the segments
        // can outlive a marker that was lost. Neither source may lower the counter.
        this.segmentSequence = new AtomicLong(Math.max(
                highestExistingSequence(tempDir, shardId),
                readPersistedSequence()));

        this.warmerThread = new Thread(this::warmupLoop, "r7-warmer-shard-" + shardId);
        this.preFault = preFault;
        this.warmerThread.setDaemon(true);
        this.warmerThread.setPriority(Thread.MIN_PRIORITY);
        this.warmerThread.start();
    }

    private void warmupLoop()
    {
        int consecutiveFailures = 0;

        while (running)
        {
            WarmedSegment warmed = null;
            try
            {
                warmed = createSegment();
                pool.put(warmed);
                warmed = null; // ownership transferred to the taker
                consecutiveFailures = 0;
            }
            catch (InterruptedException e)
            {
                Thread.currentThread().interrupt();
                break;
            }
            catch (IOException | UncheckedIOException e)
            {
                if (++consecutiveFailures >= MAX_CONSECUTIVE_WARMUP_FAILURES)
                {
                    // Retrying for ever while getNextSegment() blocks on an empty pool is the
                    // worst failure a fail-closed gateway can have: no error, no rejected
                    // request, no exit code — just a hang, and a log line repeating the
                    // reason to nobody. A permanent cause is easy to reach (a full disk, a
                    // read-only mount, a filesystem without atomic rename, or the sequence
                    // marker failing to fsync), so the caller has to be told.
                    warmupFailure = e;
                    log.error("Giving up warming segments for shard {} after {} consecutive failures; "
                                    + "callers waiting for a segment will now fail with this cause.",
                            shardId, consecutiveFailures, e);
                    break;
                }

                log.error("Failed to warm up next segment for shard {} (attempt {} of {})",
                        shardId, consecutiveFailures, MAX_CONSECUTIVE_WARMUP_FAILURES, e);
                try
                {
                    Thread.sleep(1000);
                }
                catch (InterruptedException ignored)
                {
                    Thread.currentThread().interrupt();
                    break;
                }
            }
            finally
            {
                // Either put() threw or we are shutting down: release the mapping and the
                // file rather than leaving an orphan behind.
                discard(warmed);
            }
        }

        // Drain anything a taker never collected.
        discard(pool.poll());
    }

    /**
     * Highest segment sequence already present for this shard, or 0 when the directory is
     * empty or unreadable. Names are {@code shard-<id>-<createdMs>-<sequence>} with an
     * optional {@code -<firstTs>-<lastTs>} once sealed, and any extension.
     */
    private static long highestExistingSequence(final Path dir, final int shardId)
    {
        if (dir == null || !Files.isDirectory(dir))
        {
            return 0L;
        }

        final String prefix = "shard-" + shardId + "-";
        try (Stream<Path> files = Files.list(dir))
        {
            return files.map(p -> p.getFileName().toString())
                    .filter(n -> n.startsWith(prefix))
                    .mapToLong(R7fJournalProvider::sequenceOf)
                    .max()
                    .orElse(0L);
        }
        catch (final IOException e)
        {
            // Starting from zero could reuse a retained segment's (shard, sequence) key,
            // and the tailer deduplicates on that key — one of the two segments would
            // simply never be read. For an audit log, refusing to start is the right
            // failure: there is no safe sequence to continue from.
            throw new UncheckedIOException(
                    "Cannot determine the highest existing segment sequence in " + dir
                            + "; refusing to start rather than risk reusing a segment key", e);
        }
    }

    /**
     * The persisted high-water mark, or 0 when there is none or it cannot be read. Zero is
     * safe here only because the caller takes the maximum of this and the sequences found
     * on disk.
     */
    private long readPersistedSequence()
    {
        if (sequenceMarkerPath == null || !Files.isRegularFile(sequenceMarkerPath))
        {
            return 0L;
        }

        try
        {
            return Long.parseLong(Files.readString(sequenceMarkerPath).trim());
        }
        catch (final IOException | NumberFormatException e)
        {
            throw new IllegalStateException("Cannot read segment sequence marker " + sequenceMarkerPath
                    + "; refusing to start rather than risk reusing a segment key", e);
        }
    }

    /**
     * Records the high-water mark, before the segment that claims it is created. A crash
     * between the two leaves the counter ahead of the segments on disk, which costs a
     * skipped sequence number and nothing else; the opposite order could hand the same key
     * to two different segments.
     */
    private void persistSequence(final long sequence)
    {
        if (sequenceMarkerPath == null)
        {
            return;
        }

        final Path tmp = sequenceMarkerPath.resolveSibling(sequenceMarkerPath.getFileName() + ".tmp");
        try
        {
            // Contents first, and forced before the rename. A rename is atomic, not durable,
            // and the two are independent: the classic delayed-allocation failure leaves the
            // new name in place over an empty file. That one at least fails closed —
            // readPersistedSequence refuses to start on an unparsable marker — but there is
            // no reason to rely on it.
            // Created fresh every time: the permissions only apply to a file being created, and a
            // .tmp an older version left behind after a crash would otherwise keep its wider mode
            // and hand it on to the marker through the rename.
            Files.deleteIfExists(tmp);
            try (final FileChannel channel = FileChannel.open(tmp,
                    Set.of(StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE),
                    JournalFiles.fileAttributes(this.tempDir)))
            {
                channel.write(ByteBuffer.wrap(Long.toString(sequence).getBytes(StandardCharsets.US_ASCII)));
                channel.force(true);
            }

            Files.move(tmp, sequenceMarkerPath, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);

            // Then the directory entry the rename created. Without this the marker can roll
            // back to its previous value after a power loss — the failure that actually
            // matters here, because it is the one that reuses a key rather than skipping one.
            forceDirectory(sequenceMarkerPath.getParent());
        }
        catch (final IOException e)
        {
            // The .tmp has to go with the failure, as a half-created segment does. close()
            // interrupts the warmer, and an interrupt landing on the channel above is a routine
            // ClosedByInterruptException - often between CREATE_NEW and the write, leaving a
            // zero-length .tmp beside the marker after every such shutdown. Only the .tmp: the
            // marker itself is either the old value or the new one, and both are valid.
            try
            {
                Files.deleteIfExists(tmp);
            }
            catch (final IOException cleanupFailed)
            {
                e.addSuppressed(cleanupFailed);
            }
            throw new UncheckedIOException("Cannot persist segment sequence marker " + sequenceMarkerPath
                    + "; refusing to create a segment with an unrecorded key", e);
        }
    }

    /**
     * Makes a directory's own contents durable, so that a rename into it survives a power
     * loss.
     * <p>
     * A failure is logged rather than thrown: the file's own contents are already forced by
     * the caller, and refusing to start a gateway because a development machine cannot sync
     * a directory would trade a narrow durability gap for a total outage.
     */
    private static void forceDirectory(final Path directory)
    {
        if (directory == null)
        {
            return;
        }
        String problem = "this platform cannot";
        try
        {
            if (JournalFiles.forceDirectory(directory))
            {
                return;
            }
        }
        catch (final IOException e)
        {
            problem = e.toString();
        }
        log.warn("Could not fsync the journal directory {}; the segment sequence marker is written but "
                + "its directory entry may not survive a power loss: {}", directory, problem);
    }

    private static long sequenceOf(final String fileName)
    {
        final String[] parts = fileName.split("-");
        if (parts.length < 4)
        {
            return 0L;
        }
        final String field = parts[3].split("\\.")[0];
        try
        {
            return Long.parseLong(field);
        }
        catch (final NumberFormatException e)
        {
            return 0L;
        }
    }

    private WarmedSegment createSegment() throws IOException
    {
        final long sequence = segmentSequence.incrementAndGet();
        persistSequence(sequence);
        final String name = String.format("shard-%d-%d-%d%s",
                shardId, System.currentTimeMillis(), sequence, R7fConstants.ACTIVE_FILE_EXTENSION
        );
        final Path nextPath = tempDir.resolve(name);

        // Anything that fails after the file exists has to take it with it. Opening creates a
        // zero-length .flux, and the warmer is interrupted here routinely — a shutdown lands
        // mid-creation whenever it lands — so without this a clean stop leaves a pre-allocated
        // orphan behind, which is both clutter and something the next startup has to reason
        // about.
        try (FileChannel channel = FileChannel.open(nextPath,
                Set.of(StandardOpenOption.READ, StandardOpenOption.WRITE, StandardOpenOption.CREATE),
                JournalFiles.fileAttributes(tempDir)))
        {
            // A shared arena: created by the warmer thread, written to by the gateway
            // threads, and closed by whichever thread retires the segment.
            final Arena arena = Arena.ofShared();
            final MemorySegment segment = channel.map(FileChannel.MapMode.READ_WRITE, 0, segmentSizeBytes, arena);

            if (preFault)
            {
                try
                {
                    segment.fill((byte) 0);
                }
                catch (InternalError e)
                {
                    arena.close();
                    Files.deleteIfExists(nextPath);
                    throw new UncheckedIOException(new IOException("Unable to pre-fault segment. Is there enough disk space?", e));
                }
            }

            // The channel closes here, but the Arena keeps the Segment alive
            log.debug("Warmed up and queued segment: {}", nextPath.getFileName());
            return new WarmedSegment(nextPath, segment, arena, sequence);
        }
        catch (final IOException | RuntimeException e)
        {
            try
            {
                Files.deleteIfExists(nextPath);
            }
            catch (final IOException cleanupFailed)
            {
                log.warn("Could not remove partially created segment {}", nextPath.getFileName(), cleanupFailed);
            }
            throw e;
        }
    }

    private void discard(final WarmedSegment warmed)
    {
        if (warmed == null)
        {
            return;
        }
        try
        {
            warmed.arena().close();
        }
        catch (final RuntimeException e)
        {
            // The mapping is still live — a shared arena refuses to close while its segment
            // is in use. Unlinking the file now would leave the writer appending into an
            // inode with no name: the entries go nowhere recoverable, rotation later fails
            // to find the path, and there is no .corrupt file and no integrity event to say
            // so. Leaving the file is recoverable at the next startup; deleting it is not.
            log.warn("Unable to release warmed segment {}; leaving the file in place for recovery",
                    warmed.path().getFileName(), e);
            return;
        }
        try
        {
            Files.deleteIfExists(warmed.path());
        }
        catch (final IOException e)
        {
            log.warn("Unable to delete unused warmed segment {}", warmed.path().getFileName(), e);
        }
    }

    /**
     * The next pre-allocated segment, waiting for the warmer if one is not ready.
     * <p>
     * Polls rather than blocking outright, so that a warmer which has given up can be noticed.
     * Waiting for ever on a pool nothing will ever fill is how a gateway stops serving without
     * saying anything — and the causes are ordinary operational ones, not exotic: a full disk,
     * a read-only mount, a sequence marker that cannot be made durable. Failing the caller
     * turns that into a rejected request with the real reason attached, which for a gateway
     * that may not serve what it cannot journal is the correct outcome.
     *
     * @throws UncheckedIOException  if warming has failed permanently; the cause is the
     *                               failure the warmer last saw
     * @throws IllegalStateException if the provider was closed while waiting
     */
    public WarmedSegment getNextSegment()
    {
        final long waitStartNanos = System.nanoTime();
        try
        {
            while (true)
            {
                final WarmedSegment warmedSegment = pool.poll(WARMUP_POLL_MILLIS, TimeUnit.MILLISECONDS);
                if (warmedSegment != null)
                {
                    final long waitedMillis = (System.nanoTime() - waitStartNanos) / 1_000_000L;
                    if (waitedMillis >= SLOW_SEGMENT_WAIT_WARN_MILLIS)
                    {
                        // The caller is inside the journal's monitor, so this was not one
                        // thread waiting — it was every writer on this shard.
                        log.warn("Waited {} ms for a warmed segment on shard {}; journal writes were blocked for that long",
                                waitedMillis, shardId);
                    }
                    log.debug("Fetched segment {} of size {}", warmedSegment.path().getFileName(), DiskSpaceUtils.formatBytes(warmedSegment.segment().byteSize()));
                    return warmedSegment;
                }

                final RuntimeException failure = asUnchecked(warmupFailure);
                if (failure != null)
                {
                    throw failure;
                }

                if (!running)
                {
                    throw new IllegalStateException("Segment provider for shard " + shardId
                            + " was closed while a caller was waiting for a segment");
                }
            }
        }
        catch (InterruptedException e)
        {
            Thread.currentThread().interrupt();
            throw new IllegalStateException("Interrupted while waiting for warmed segment", e);
        }
    }

    private RuntimeException asUnchecked(final Exception failure)
    {
        if (failure == null)
        {
            return null;
        }
        final IOException cause = failure instanceof UncheckedIOException unchecked
                ? unchecked.getCause()
                : (IOException) failure;
        return new UncheckedIOException("Cannot provide a journal segment for shard " + shardId
                + ": warming it has failed permanently", cause);
    }

    public boolean isPreFault()
    {
        return preFault;
    }

    /**
     * The zstd level this provider's journal writes with, or 0 for none.
     */
    public int getCompressionLevel()
    {
        return compressionLevel;
    }

    /**
     * Whether zstd works here, proven by doing what the journal does with it: a streamed,
     * flushed compression and its decompression.
     * <p>
     * Loading the library is not proof. zstd-jni binds through FFM on JDK 22 and later, and a
     * runtime that cannot make those downcalls loads the library fine and then fails on first
     * use — with an {@link Error}, inside a request. That is how the native image, before it
     * was dropped, failed every journaled request closed with a 500. Anything that goes wrong here goes wrong at startup instead,
     * and an audit journal written uncompressed beats a gateway that cannot serve.
     */
    private static boolean zstdAvailable(final int shardId)
    {
        try
        {
            final byte[] sample = "r7 journal compression probe".getBytes(StandardCharsets.ISO_8859_1);
            final ByteBuffer plain = ByteBuffer.allocateDirect(sample.length).put(sample).flip();
            final ByteBuffer packed = ByteBuffer.allocateDirect(1024);
            try (com.github.luben.zstd.ZstdCompressCtx compressor = new com.github.luben.zstd.ZstdCompressCtx().setLevel(MIN_COMPRESSION_LEVEL);
                 com.github.luben.zstd.ZstdDecompressCtx decompressor = new com.github.luben.zstd.ZstdDecompressCtx())
            {
                while (!compressor.compressDirectByteBufferStream(packed, plain, com.github.luben.zstd.EndDirective.FLUSH))
                {
                    // until flushed
                }
                packed.flip();
                final ByteBuffer restored = ByteBuffer.allocateDirect(sample.length * 2);
                decompressor.decompressDirectByteBufferStream(restored, packed);
                restored.flip();
                final byte[] back = new byte[restored.remaining()];
                restored.get(back);
                if (java.util.Arrays.equals(sample, back))
                {
                    return true;
                }
                throw new IllegalStateException("zstd round trip returned different bytes");
            }
        }
        catch (final Throwable e)
        {
            log.warn("Shard {}: zstd does not work on this platform ({}); writing the journal uncompressed",
                    shardId, e.toString());
            return false;
        }
    }

    public long getSegmentSizeBytes()
    {
        return segmentSizeBytes;
    }

    /**
     * @throws JournalNotStoppedException if the warmer is still running, and may still create a
     *                                    segment
     */
    @Override
    public void close()
    {
        running = false;
        warmerThread.interrupt();
        // Give the warmer a moment to release a segment it is holding, so a clean
        // shutdown does not leave a pre-allocated orphan behind.
        final boolean stopped = ended(warmerThread, Duration.ofSeconds(5));

        // Every segment the warmer ran ahead on, not just one: the queue holds several now,
        // and each is a mapped region and a pre-allocated file. Leaving any behind orphans the
        // mapping and leaves a .flux for the next startup to recover.
        for (WarmedSegment queued = pool.poll(); queued != null; queued = pool.poll())
        {
            discard(queued);
        }
        if (!stopped)
        {
            throw new JournalNotStoppedException("Warmer thread for shard " + shardId + " did not stop in time");
        }
    }

    /**
     * Waits for a thread to end. An interrupt does not cut that short, and is kept for the caller.
     *
     * @return whether it did, within the time given
     */
    static boolean ended(final Thread thread, final Duration timeout)
    {
        final long deadline = System.nanoTime() + timeout.toNanos();
        boolean interrupted = false;
        try
        {
            while (thread.isAlive())
            {
                final long left = deadline - System.nanoTime();
                if (left <= 0)
                {
                    return false;
                }
                try
                {
                    thread.join(Duration.ofNanos(left));
                }
                catch (final InterruptedException e)
                {
                    interrupted = true;
                }
            }
            return true;
        }
        finally
        {
            if (interrupted)
            {
                Thread.currentThread().interrupt();
            }
        }
    }

    // We must pass the Arena along with the Segment so the hot path can close it on rollover
    public record WarmedSegment(Path path, MemorySegment segment, Arena arena, long segmentSequence)
    {
    }
}
