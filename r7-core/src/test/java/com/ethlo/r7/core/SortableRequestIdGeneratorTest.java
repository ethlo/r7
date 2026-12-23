package com.ethlo.r7.core;

import static org.assertj.core.api.Assertions.assertThat;

import java.util.HashSet;
import java.util.Set;

import org.junit.jupiter.api.Test;

class SortableRequestIdGeneratorTest
{
    private final SortableRequestIdGenerator generator = new SortableRequestIdGenerator();

    @Test
    void anIdIsATimestampAndSixtyFourRandomBitsInBase58()
    {
        final long before = System.currentTimeMillis();
        final String id = generator.generate();
        final long after = System.currentTimeMillis();

        assertThat(id).hasSize(19).matches("[1-9A-HJ-NP-Za-km-z]+");
        assertThat(generator.parseTimestamp(id)).isBetween(before, after);
    }

    @Test
    void idsSortByTime() throws InterruptedException
    {
        final String first = generator.generate();
        Thread.sleep(2);
        final String second = generator.generate();
        assertThat(first.compareTo(second)).isNegative();
    }

    @Test
    void theRandomPartUsesItsWholeRange()
    {
        // The leading random character carries the top bits: 2^64 / 58^10 puts it anywhere in
        // the first 43 letters of the alphabet, and with only 63 bits it would stop at 22
        final String alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
        int highest = 0;
        for (int i = 0; i < 20_000; i++)
        {
            highest = Math.max(highest, alphabet.indexOf(generator.generate().charAt(8)));
        }
        assertThat(highest).isBetween(22, 42);
        final Set<String> ids = new HashSet<>();
        for (int i = 0; i < 100_000; i++)
        {
            ids.add(generator.generate());
        }
        assertThat(ids).hasSize(100_000);
    }
}
