package com.ethlo.r7.reaper;

import static org.assertj.core.api.Assertions.assertThat;

import java.util.List;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.compat.SidecarConfigCases;

/**
 * The reaper's half of the configuration compatibility corpus in {@code compat/config/reaper}
 * (see {@code compat/README.md}).
 */
class ReaperConfigCompatTest
{
    private static final SidecarConfigCases CASES = new SidecarConfigCases("reaper", "reaper.yaml");

    static List<SidecarConfigCases.Case> docsCases()
    {
        return CASES.docsCases();
    }

    static List<SidecarConfigCases.Case> handWrittenCases()
    {
        return CASES.handWrittenCases();
    }

    @Test
    void generatedCaseDirectoriesAreCurrent()
    {
        assertThat(CASES.checkDocsCaseNames()).isNull();
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("docsCases")
    void docs(final SidecarConfigCases.Case c)
    {
        assertThat(GoldenFiles.checkInputs(c.dir(), c.inputs())).isEmpty();
        check(c);
    }

    @ParameterizedTest(name = "{0}")
    @MethodSource("handWrittenCases")
    void handWritten(final SidecarConfigCases.Case c)
    {
        check(c);
    }

    private static void check(final SidecarConfigCases.Case c)
    {
        final String expected = CASES.expected(c, ReaperMain::loadConfig);
        assertThat(GoldenFiles.check(c.dir().resolve("expected.json"), expected)).isNull();
    }
}
