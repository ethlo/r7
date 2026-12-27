package com.ethlo.r7.tailer.app;

import static org.assertj.core.api.Assertions.assertThat;

import java.io.IOException;
import java.io.InputStream;
import java.io.UncheckedIOException;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.TreeSet;
import java.util.stream.Stream;

import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;

import com.ethlo.r7.api.IpSource;
import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.journal.api.BodyChecksum;
import com.ethlo.r7.journal.api.ExchangeCompletionListener;
import com.ethlo.r7.journal.api.JournalExchange;
import com.ethlo.r7.journal.api.JournalIntegrityListener;
import com.ethlo.r7.journal.api.JournalLevel;
import com.ethlo.r7.journal.api.ReassemblyOptions;
import com.ethlo.r7.r7f.R7Tailer;
import com.ethlo.r7.r7f.R7fJournal;
import com.ethlo.r7.r7f.R7fJournalProvider;
import com.ethlo.r7.journal.api.TailerProgress;
import com.ethlo.r7.util.FastGatewayAttributes;
import com.ethlo.r7.util.MutableFastGatewayHeaders;

/**
 * The checkpoint file a tailer leaves in the middle of a segment, with exchanges open and one its
 * consumer refused, and what a tailer that starts from it delivers ({@code compat/checkpoints},
 * see {@code compat/README.md}). Either tailer can carry on where the other stopped as long as
 * both leave this file and read this one.
 */
class CheckpointCompatTest
{
    static final String GENERATE_PROPERTY = "r7.compat.checkpoints.generate";

    private static final Path ROOT = GoldenFiles.root().resolve("checkpoints");
    private static final String GOLDEN = "checkpoints.properties";

    @TempDir
    Path tmp;

    @BeforeAll
    static void generate() throws IOException
    {
        if (Boolean.getBoolean(GENERATE_PROPERTY))
        {
            writeJournal(ROOT.resolve("codec0").resolve("segments"), 0);
            writeJournal(ROOT.resolve("codec2").resolve("segments"), 1);
        }
    }

    @ParameterizedTest
    @ValueSource(strings = {"codec0", "codec2"})
    void aTailerCarriesOnFromTheCheckpoints(final String name) throws IOException
    {
        final Path dir = ROOT.resolve(name);
        final List<Path> segments = list(dir.resolve("segments"));
        final Path journals = Files.createDirectories(this.tmp.resolve("journals"));
        final Path checkpoints = Files.createDirectories(this.tmp.resolve("checkpoints"));
        Files.copy(segments.getFirst(), journals.resolve(segments.getFirst().getFileName()));

        final List<String> delivered = read(journals, checkpoints, true);
        assertThat(GoldenFiles.check(dir.resolve("expected-before.txt"), String.join("", delivered))).isNull();
        assertThat(GoldenFiles.check(dir.resolve(GOLDEN), normalized(checkpoints.resolve(TailerProgress.FILE_NAME)))).isNull();

        // From the file that is checked in, not the one just written
        Files.copy(dir.resolve(GOLDEN), checkpoints.resolve(TailerProgress.FILE_NAME), StandardCopyOption.REPLACE_EXISTING);
        Files.copy(segments.getLast(), journals.resolve(segments.getLast().getFileName()));
        final List<String> after = read(journals, checkpoints, false);
        assertThat(GoldenFiles.check(dir.resolve("expected-after.txt"), String.join("", after))).isNull();
    }

    private static List<String> read(final Path journals, final Path checkpoints, final boolean refuse) throws IOException
    {
        final List<String> delivered = new ArrayList<>();
        final ExchangeCompletionListener listener = new ExchangeCompletionListener()
        {
            @Override
            public void onComplete(final JournalExchange exchange)
            {
                if (refuse && exchange.getRequestId().equals("refused"))
                {
                    throw new UncheckedIOException(new IOException("not now"));
                }
                final StringBuilder body = new StringBuilder();
                if (exchange.getRequestBodyFragments() != null)
                {
                    exchange.getRequestBodyFragments().forEach(b -> body.append(StandardCharsets.ISO_8859_1.decode(b.duplicate())));
                }
                delivered.add(exchange.getRequestId() + ": " + body + "\n");
            }
        };
        final R7Tailer tailer = new R7Tailer(journals, checkpoints, listener, JournalIntegrityListener.NOOP, ReassemblyOptions.DEFAULTS.withMaxAge(Duration.ofDays(3650)));
        tailer.runTick();
        tailer.shutdown();
        return delivered;
    }

    /**
     * The file's entries in order, without the time it was written; the ids of the open exchanges
     * are a set, whose order means nothing.
     */
    private static String normalized(final Path file) throws IOException
    {
        final Properties properties = new Properties();
        try (InputStream in = Files.newInputStream(file))
        {
            properties.load(in);
        }
        final StringBuilder text = new StringBuilder("# The time it was written stands here\n");
        final TreeSet<String> ids = new TreeSet<>();
        for (final String key : new TreeSet<>(properties.stringPropertyNames()))
        {
            if (key.startsWith("open.0."))
            {
                ids.add(properties.getProperty(key));
            }
            else
            {
                text.append(key).append('=').append(properties.getProperty(key).replace(":", "\\:")).append('\n');
            }
        }
        int n = 0;
        for (final String id : ids)
        {
            text.append("open.0.").append(n++).append('=').append(id).append('\n');
        }
        return text.toString();
    }

    private static void writeJournal(final Path directory, final int compressionLevel) throws IOException
    {
        Files.createDirectories(directory);
        for (final Path file : list(directory))
        {
            Files.delete(file);
        }
        try (R7fJournal journal = new R7fJournal(new R7fJournalProvider(directory, 0, 128 * 1024, false, compressionLevel)))
        {
            begin(journal, "done");
            end(journal, "done");
            begin(journal, "open-1");
            body(journal, "open-1", "one, ");
            begin(journal, "refused");
            body(journal, "refused", "whole");
            begin(journal, "open-2");
            end(journal, "refused");
            body(journal, "open-1", "two, ");
            begin(journal, "after");
            end(journal, "after");
        }
        try (R7fJournal journal = new R7fJournal(new R7fJournalProvider(directory, 0, 128 * 1024, false, compressionLevel)))
        {
            body(journal, "open-1", "three");
            end(journal, "open-1");
            end(journal, "open-2");
        }
        for (final Path file : list(directory))
        {
            if (!file.toString().endsWith(".r7f"))
            {
                Files.delete(file);
            }
        }
    }

    private static void begin(final R7fJournal journal, final String id) throws IOException
    {
        journal.clientRequest(JournalLevel.FULL, id, ByteBuffer.wrap(("POST /" + id + " HTTP/1.1").getBytes(StandardCharsets.ISO_8859_1)),
                new MutableFastGatewayHeaders(), InetAddress.getLoopbackAddress(), IpSource.SOCKET);
    }

    private static void body(final R7fJournal journal, final String id, final String piece)
    {
        journal.requestBody(id, ByteBuffer.wrap(piece.getBytes(StandardCharsets.ISO_8859_1)));
    }

    private static void end(final R7fJournal journal, final String id)
    {
        journal.endExchange(id, new FastGatewayAttributes(), 1L, 2L, 200, 0L, 0L, 0L, 0L, 0L, 0L, 0L,
                BodyChecksum.NOT_RECORDED, BodyChecksum.NOT_RECORDED, false, false);
    }

    private static List<Path> list(final Path directory) throws IOException
    {
        try (Stream<Path> files = Files.list(directory))
        {
            return files.sorted().toList();
        }
    }
}
