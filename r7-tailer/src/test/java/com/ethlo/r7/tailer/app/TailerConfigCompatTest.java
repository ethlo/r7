package com.ethlo.r7.tailer.app;

import static org.assertj.core.api.Assertions.assertThat;

import java.util.List;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.compat.SidecarConfigCases;
import com.ethlo.r7.tailer.TailerRunner;

/**
 * The tailer's half of the configuration compatibility corpus in {@code compat/config/tailer}
 * (see {@code compat/README.md}).
 */
class TailerConfigCompatTest
{
    private static final SidecarConfigCases CASES = new SidecarConfigCases("tailer", "tailer.yaml");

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
        final String expected = CASES.expected(c, file -> TailerRunner.loadConfig(file, TailerAppConfig.class, TailerAppConfig::standard));
        assertThat(GoldenFiles.check(c.dir().resolve("expected.json"), expected)).isNull();
    }
}
