package com.ethlo.r7.server.blocking;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.UnknownHostException;
import java.nio.file.Path;
import java.util.List;
import java.util.TreeSet;
import java.util.function.Function;
import java.util.regex.Pattern;
import java.util.stream.IntStream;

import org.junit.jupiter.api.Test;

import com.ethlo.r7.compat.GoldenFiles;
import com.ethlo.r7.config.HumanUnits;
import com.ethlo.r7.config.TargetConfig;
import com.ethlo.r7.journal.JournalSecurity;
import com.ethlo.r7.journal.QueryParameterNameSet;
import com.ethlo.r7.journal.RedactingQuery;
import com.ethlo.r7.server.RemoteAddressResolver;
import com.ethlo.r7.server.RequestPathGuard;
import com.ethlo.r7.server.RequestPaths;
import com.ethlo.r7.upstream.TargetAddress;
import com.ethlo.r7.util.CidrRange;
import com.ethlo.r7.util.Fingerprint;
import com.ethlo.r7.util.MutableFastGatewayHeaders;
import com.ethlo.r7.util.PathEncoder;
import com.ethlo.r7.validation.ValidationResult;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.SerializationFeature;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.node.ArrayNode;
import tools.jackson.databind.node.ObjectNode;

/**
 * Input and output pairs of the pure functions r7's behaviour rests on, in
 * {@code compat/vectors} (see {@code compat/README.md}). The inputs are chosen here, the outputs
 * are whatever the Java implementation returns for them, and another implementation must return
 * the same.
 */
class CompatVectorsTest
{
    private static final Path DIR = GoldenFiles.root().resolve("vectors");
    private static final ObjectMapper JSON = JsonMapper.builder().enable(SerializationFeature.INDENT_OUTPUT).build();

    static final String KEY = "compat-fingerprint-key-of-at-least-32-characters";

    @Test
    void fingerprints()
    {
        final Fingerprint fingerprint = Fingerprint.of(KEY);
        final ObjectNode root = JSON.createObjectNode();
        root.put("key", KEY);
        final ArrayNode cases = root.putArray("cases");
        for (final String value : List.of("", "a", "Bearer abc.def.ghi", "Basic YWxpY2U6c2VjcmV0", "s3cret", "role=admin", "æøå", "x".repeat(1000), "line\ttab", "ÿ"))
        {
            cases.addObject().put("value", value).put("fingerprint", fingerprint.fingerprint(value));
        }
        write("fingerprints.json", root);
    }

    @Test
    void humanUnits()
    {
        final ObjectNode root = JSON.createObjectNode();
        root.set("durations", outcomes(List.of("1ms", "10ms", "5s", "2m", "1h", "3d", "24d", "0s", "0ms", "1500ms", "90s", " 5s", "5S", "5 s", "5", "-5s", "1.5s", "5sec", "", "PT5S", "9223372036854775807ms", "9223372036854775808ms", "153722867280912931m", "99999999999999999999d"),
                text -> HumanUnits.parseDuration(text).toMillis()));
        root.set("data_sizes", outcomes(List.of("1", "1B", "1KB", "8KB", "1MB", "2MB", "200MB", "1GB", "1kb", "1Kb", "1KiB", "1K", "1.5MB", "-1KB", "", "64 KB", "2TB", "9223372036854775807kb", "99999999999999999999"),
                text -> HumanUnits.parseDataSize(text).bytes()));
        write("human-units.json", root);
    }

    @Test
    void cidrRanges()
    {
        final ObjectNode root = JSON.createObjectNode();
        final ArrayNode parse = root.putArray("parse");
        for (final String cidr : List.of("10.0.0.0/8", "10.1.2.3/8", "192.168.1.1", "192.168.1.1/32", "0.0.0.0/0", "::1", "::1/128", "2001:db8::/32", "10.0.0.0/33", "2001:db8::/129", "10.0.0/8", "localhost", "", "10.0.0.0/-1", "::ffff:10.0.0.1/128", "[::1]", "fe80::1%3", "10.0.0.0/２４", "2001:db8::010.0.0.1/128", "::ffff:010.0.0.1/128", "2001:db8::10.0.0/128", "2001:db8::10.0.0.1/128", "64:ff9b::192.0.2.33/128"))
        {
            final ObjectNode c = parse.addObject().put("cidr", cidr);
            try
            {
                c.put("range", CidrRange.parse(cidr).toString());
            }
            catch (final RuntimeException e)
            {
                c.put("error", e.getMessage());
            }
        }
        final ArrayNode contains = root.putArray("contains");
        final String[][] pairs = {
                {"10.0.0.0/8", "10.255.255.255"}, {"10.0.0.0/8", "11.0.0.0"}, {"192.168.1.1", "192.168.1.1"}, {"192.168.1.1", "192.168.1.2"},
                {"0.0.0.0/0", "8.8.8.8"}, {"0.0.0.0/0", "::1"}, {"::1/128", "::1"}, {"2001:db8::/32", "2001:db8:ffff::1"}, {"2001:db8::/32", "2001:db9::1"},
                {"10.0.0.0/8", "::ffff:10.0.0.1"}, {"172.16.0.0/12", "172.31.255.255"}, {"172.16.0.0/12", "172.32.0.0"}};
        for (final String[] pair : pairs)
        {
            contains.addObject().put("cidr", pair[0]).put("address", pair[1]).put("contains", CidrRange.parse(pair[0]).contains(address(pair[1])));
        }
        write("cidr-ranges.json", root);
    }

    /**
     * Each target URL: the problems {@code TargetConfig} reports, or where the upstream client
     * sends requests for it.
     */
    @Test
    void targetUrls()
    {
        final ObjectNode root = JSON.createObjectNode();
        final ArrayNode targets = root.putArray("targets");
        for (final String url : List.of(
                "http://127.0.0.1:9", "http://localhost", "https://api.example.com", "HTTPS://API.example.com:8443/",
                "http://api.example.com/base", "http://api.example.com/base/", "http://api.example.com/a%20b/c%2Fd",
                "http://api.example.com:80", "https://api.example.com:443/", "http://api.example.com:0", "http://api.example.com:65535",
                "http://api.example.com:65536", "http://api.example.com:99999999999", "http://api.example.com:/x",
                "http://[::1]:8080/x", "http://[2001:db8::1]", "http://[fe80::1%25eth0]", "http://api.example.com.",
                "http://api.example.com/x?q=1", "http://api.example.com/x#frag", "http://api.example.com?q", "http://api_x.example.com",
                "http://-api.example.com", "http://api.example.com/a b", "http://123", "http://10.0.0.1", "http://010.0.0.1",
                "http://api.example.com/ü", "ftp://api.example.com", "api.example.com", "//api.example.com", "http:/api.example.com",
                "http://", "http:///x", "http://user:pw@api.example.com", "", " http://api.example.com", "http://api.example.com/\\x",
                "http://300.1.1.1", "http://10.0.0.256", "http://1.2.3", "http://0.0.0.0", "http://api.example.com:065", "http://api.example.com:-1",
                "http://ex%41mple.com", "  ", "http://api.example.com/x?", "http://[::ffff:192.168.001.1]/x", "http://[::ffff:192.168.1.1]/x",
                "http://[::ffff:192.168.1.256]/x", "http://[::1.2.3.0004]/x", "http://[64:ff9b::192.0.2.33]:8080"))
        {
            final ObjectNode c = targets.addObject().put("url", url);
            final ValidationResult result = new ValidationResult();
            new TargetConfig(url).validate(result);
            if (result.hasErrors())
            {
                final ArrayNode errors = c.putArray("errors");
                result.problems().forEach(p -> errors.add(p.message()));
                continue;
            }
            final TargetAddress address = TargetAddress.of(URI.create(url));
            c.put("host", address.host()).put("port", address.port()).put("secure", address.secure())
                    .put("base_path", address.basePath()).put("host_header", address.hostHeader());
        }
        write("target-urls.json", root);
    }

    @Test
    void requestPaths()
    {
        final ObjectNode root = JSON.createObjectNode();
        final ArrayNode cases = root.putArray("cases");
        for (final String raw : List.of("/", "/api/orders", "/a%20b", "/a%2Fb", "/a%3Fb", "/%41", "/caf%C3%A9", "/%E2%82%AC", "/a/../b", "/a/./b", "/..", "/a/..;x/b", "/a%2e%2e/b",
                "/%2e%2e/admin", "/a\\b", "/a%5Cb", "/a%", "/a%2", "/a%zz", "/a%00b", "/a%FF", "/a%2580", "/a%25ff", "//double", "/a;b=c", "/files/~user", "/q?x=1"))
        {
            final ObjectNode c = cases.addObject().put("raw", raw);
            try
            {
                final String decoded = RequestPaths.decode(raw);
                c.put("decoded", decoded);
                final RequestPathGuard.Violation violation = RequestPathGuard.check(decoded);
                c.put("violation", violation != null ? violation.name() : null);
                c.put("encoded", PathEncoder.encode(decoded));
            }
            catch (final RuntimeException e)
            {
                c.put("error", e.getMessage());
            }
        }
        final ArrayNode values = root.putArray("query_values");
        for (final String value : List.of("a b", "a+b", "a&b=c", "æ", "/path?x", "100%", "~-._", "#frag"))
        {
            values.addObject().put("decoded", value).put("encoded", PathEncoder.encodeQueryValue(value));
        }
        write("request-paths.json", root);
    }

    @Test
    void safeHeaders()
    {
        final ObjectNode root = JSON.createObjectNode();
        root.putPOJO("request", new TreeSet<>(JournalSecurity.SAFE_REQUEST_HEADERS.names()));
        root.putPOJO("response", new TreeSet<>(JournalSecurity.SAFE_RESPONSE_HEADERS.names()));
        write("safe-headers.json", root);
    }

    @Test
    void redactedQueries()
    {
        final Fingerprint fingerprint = Fingerprint.of(KEY);
        final ObjectNode root = JSON.createObjectNode();
        root.put("key", KEY);
        final ArrayNode cases = root.putArray("cases");
        final List<String> queries = List.of("page=2&api_key=s3cret&q=shoes", "q=a+b", "q=a%20b", "p%61ge=3", "Page=3", "PAGE=3&page=4", "s3cret-token", "q=", "=v", "&&", "page", "a=1&a=2&a=3",
                "q=%ZZ", "q=%E2%82%AC", "q=a=b", "",
                // Values that are fingerprinted as decoded: malformed escapes are kept as written,
                // a sign in an escape is not hex either, and bad UTF-8 decodes to U+FFFD
                "k=%ZZ", "k=%", "k=a%2", "k=%+1", "k=%-1", "k=%-0", "k=%FF", "k=%C3%A6", "k=\u00e6", "k=a+b", "k=%2B%26",
                "%71=1", "%6B=v", "q%3D=1", "s%3Cret", "k%=1", "\u00e6=1",
                // How many U+FFFD malformed UTF-8 becomes: a surrogate's three bytes are one
                "k=%ED%A0%80", "k=%ED%A0", "k=%ED%A0A", "k=%E0%80%80", "k=%F0%9F%98", "k=%F4%90%80%80",
                // Letters that are equal ignoring case by a simple mapping only
                "L%C4%B0MIT=1", "limit=1", "%F0%90%90%80=1", "%F0%90%90%A8=1", "%E1%BE%88=1", "stra%C3%9Fe=1", "STRASSE=1");
        final List<String> safeNames = List.of("page", "q", "limit", "\ud801\udc28", "\u1f80", "stra\u00dfe");
        for (final boolean caseSensitive : List.of(false, true))
        {
            final QueryParameterNameSet safe = QueryParameterNameSet.of(safeNames, !caseSensitive);
            for (final String query : queries)
            {
                cases.addObject().put("query", query).putPOJO("safe", safeNames).put("case_sensitive", caseSensitive)
                        .put("redacted", RedactingQuery.redact(query, safe, fingerprint));
            }
        }
        write("redacted-queries.json", root);
    }

    @Test
    void remoteAddresses()
    {
        final ObjectNode root = JSON.createObjectNode();
        final List<String> trusted = List.of("10.0.0.0/8", "::1/128");
        root.putPOJO("trusted_proxies", trusted);
        final RemoteAddressResolver resolver = new RemoteAddressResolver(trusted.stream().map(CidrRange::parse).toList());
        final ArrayNode cases = root.putArray("cases");
        final String[][] inputs = {
                // peer, X-Forwarded-For lines (| separated), X-Real-IP
                {"203.0.113.7", "", ""},
                {"203.0.113.7", "1.2.3.4", ""},
                {"10.0.0.1", "", ""},
                {"10.0.0.1", "198.51.100.1", ""},
                {"10.0.0.1", "6.6.6.6, 198.51.100.1", ""},
                {"10.0.0.1", "198.51.100.1, 10.0.0.2", ""},
                {"10.0.0.1", "10.0.0.3, 10.0.0.2", ""},
                {"10.0.0.1", "6.6.6.6|198.51.100.1", ""},
                {"10.0.0.1", "", "198.51.100.9"},
                {"10.0.0.1", "198.51.100.1", "198.51.100.9"},
                {"10.0.0.1", "not-an-ip", ""},
                {"10.0.0.1", "198.51.100.1, garbage", ""},
                {"10.0.0.1", " , ", ""},
                {"10.0.0.1", "[2001:db8::1]", ""},
                {"10.0.0.1", "2001:db8::1", ""},
                {"10.0.0.1", "198.51.100.1:4711", ""},
                {"::1", "198.51.100.1", ""},
                {"10.0.0.1", "unknown", ""}};
        for (final String[] input : inputs)
        {
            final MutableFastGatewayHeaders headers = new MutableFastGatewayHeaders();
            if (!input[1].isEmpty())
            {
                for (final String line : input[1].split("\\|"))
                {
                    headers.add("X-Forwarded-For", line);
                }
            }
            if (!input[2].isEmpty())
            {
                headers.add("X-Real-IP", input[2]);
            }
            final RemoteAddressResolver.RemoteInfo info = resolver.resolve(new InetSocketAddress(address(input[0]), 40000), headers);
            final ObjectNode c = cases.addObject().put("peer", input[0]);
            c.putPOJO("x_forwarded_for", input[1].isEmpty() ? List.of() : List.of(input[1].split("\\|")));
            c.put("x_real_ip", input[2].isEmpty() ? null : input[2]);
            c.put("address", info.address() != null ? info.address().getHostAddress() : null);
            c.put("source", info.source().name());
            c.put("trusted_peer", info.trustedPeer());
        }
        write("remote-addresses.json", root);
    }

    /**
     * What {@code java.util.regex} means by the syntax other engines read differently: for each
     * pattern, the characters it matches as a whole, of those to U+00FF and a few beyond whose
     * properties are settled; and for each pair, whether the pattern is found in the text.
     */
    @Test
    void regexes()
    {
        final int[] characters = IntStream.concat(IntStream.rangeClosed(0, 0xFF),
                IntStream.of(0x100, 0x3B1, 0x661, 0x1680, 0x180E, 0x2003, 0x200A, 0x2028, 0x2029, 0x20AC, 0x3000, 0x4E00, 0x1F600)).toArray();
        final ObjectNode root = JSON.createObjectNode();
        final ArrayNode beyond = root.putArray("beyond_ff");
        IntStream.of(characters).filter(c -> c > 0xFF).forEach(c -> beyond.add(Integer.toHexString(c)));
        final ArrayNode classes = root.putArray("classes");
        for (final String pattern : List.of(
                ".", "(?s).", "(?d).", "(?s:.)", "(?-s).", "[.]",
                "\\d", "\\D", "\\w", "\\W", "\\s", "\\S", "\\h", "\\H", "\\v", "\\V", "[\\h]", "[^\\h]", "[\\v]", "[\\H\\d]", "[^\\V]",
                "\\p{Lower}", "\\p{Upper}", "\\p{ASCII}", "\\p{Alpha}", "\\p{Digit}", "\\p{Alnum}", "\\p{Punct}", "\\p{Graph}", "\\p{Print}", "\\p{Blank}", "\\p{Cntrl}",
                "\\p{XDigit}", "\\p{Space}", "\\P{Alpha}", "\\P{Punct}", "[\\p{Punct}]", "[^\\p{Alpha}]", "[\\p{Alnum}_-]", "\\p{L1}", "\\p{LD}", "\\p{all}",
                "\\p{L}", "\\pL", "\\P{L}", "\\p{Lu}", "\\p{IsL}", "\\p{IsAlphabetic}", "\\p{IsLatin}", "\\p{IsDigit}", "\\p{N}", "\\p{Sc}",
                "(?U)\\w", "(?U)\\d", "(?U)\\s", "(?U)\\h", "(?U)\\p{Lower}", "(?U)\\p{Upper}", "(?U)\\p{Alpha}", "(?U)\\p{Digit}", "(?U)\\p{Alnum}", "(?U)\\p{Punct}",
                "(?U)\\p{Graph}", "(?U)\\p{Print}", "(?U)\\p{Blank}", "(?U)\\p{Cntrl}", "(?U)\\p{XDigit}", "(?U)\\p{Space}",
                "[+--]", "[+--9]", "[\\+--]", "[--9]", "[^--9]", "[--]", "[a-c~~b]", "[a~~b]", "[:a]", "[^:]", "[]a]", "[a-]", "[-a]", "[\\-a]", "[a&b]",
                "[\\t--]", "[---]", "[a.-]", "[]a.]", "[^]a.]", "[[]a]b]", "[[:alpha:]]", "[^[:digit:]]", "[a^]", "[a[^b]c]", "[\\v-\\r]", "[\\t-\\v]",
                "(?x)[ --9]", "(?x)[ ^a]", "(?x)[[: alpha:]]", "(?x)[a & b]", "(?x)[a - c]", "(?x)[a&#x\n&b a]", "(?x)[\\ \\#]",
                "[a-z&&[^bc]]", "[a-z&&b-d]", "[a-z&&[b-d]&&c]", "[^a[b]]", "[^a-c&&b]", "[a-c[x-z]]", "[\\w&&[^\\d]]",
                "\\0101", "\\041", "\\0377", "[\\0101]", "[\\07-\\011]", "\\x41", "\\x{41}", "\\u0041", "\\cA", "[\\x41-\\x43]", "\\a", "\\e", "\\f", "\\t",
                "\\<", "\\>", "\\-", "\\_", "\\/", "\\@", "\\\"", "\\Q.\\E", "[\\Qa-c\\E]", "(?x)[a b]", "(?x) a b?", "(?iu)k", "(?iu)\u017F"))
        {
            classes.addObject().put("pattern", pattern).put("matches", ranges(characters, Pattern.compile(pattern)));
        }
        final ArrayNode finds = root.putArray("finds");
        final String[][] pairs = {
                {"a.b", "a\rb"}, {"a.b", "a\nb"}, {"(?s)a.b", "a\r\nb"}, {"(?s)a..b", "a\r\nb"}, {"(?s:a.)b.", "a\nb\n"}, {"(?s:a.)b.", "a\nbc"},
                {"a\\Rb", "a\r\nb"}, {"a\\h+b", "a \tb"}, {"a\\h+b", "acdb"}, {"^[\\h\\v]+$", " \u2028"}, {"\\bab\\b", "x ab."}, {"\\bab\\b", "xab"},
                {"^\\p{Alnum}+$", "abc1"}, {"^\\p{Alnum}+$", "abæ1"}, {"^(?U)\\p{Alnum}+$", "abæ1"}, {"^(?U)a(?-U)\\p{Alnum}$", "aæ"}, {"^(?U:\\p{Alnum})\\p{Alnum}$", "ææ"}, {"^(?U:\\p{Alnum})\\p{Alnum}$", "æa"}, {"^(?:(?U)\\w)\\w$", "ææ"}, {"^\\w(?U)[\\w]$", "aæ"}, {"^(?U)\\w(?-U)[\\w]$", "ææ"}, 
                {"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\1\\x30$", "abcdefghija0"}, {"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\1\\Q0\\E$", "abcdefghija0"}, {"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\1\\060$", "abcdefghija0"}, {"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\\10$", "abcdefghijj"}, 
                {"a\\<b", "a<b"}, {"^a\\Z", "a\n"}, {"^a\\z", "a\n"},
                {"(?m)^b$", "a\nb\nc"}, {"\\w+@\\w+", "post a@b"}, {"(a)(b)?\\1", "aa"}, {"^(?!/admin).*$", "/admin/x"}, {"^(?!/admin).*$", "/x"}};
        for (final String[] pair : pairs)
        {
            finds.addObject().put("pattern", pair[0]).put("text", pair[1]).put("found", Pattern.compile(pair[0]).matcher(pair[1]).find());
        }
        write("regexes.json", root);
    }

    /** The code points of {@code characters} that {@code pattern} matches, as {@code 30-39 5f}. */
    private static String ranges(final int[] characters, final Pattern pattern)
    {
        final StringBuilder result = new StringBuilder();
        for (int i = 0; i < characters.length; i++)
        {
            if (!pattern.matcher(Character.toString(characters[i])).matches())
            {
                continue;
            }
            final int from = i;
            while (i + 1 < characters.length && characters[i + 1] == characters[i] + 1 && pattern.matcher(Character.toString(characters[i + 1])).matches())
            {
                i++;
            }
            result.append(result.isEmpty() ? "" : " ").append(Integer.toHexString(characters[from]));
            if (i > from)
            {
                result.append('-').append(Integer.toHexString(characters[i]));
            }
        }
        return result.toString();
    }

    private static ArrayNode outcomes(final List<String> inputs, final Function<String, Long> parse)
    {
        final ArrayNode result = JSON.createArrayNode();
        for (final String input : inputs)
        {
            final ObjectNode c = result.addObject().put("text", input);
            try
            {
                c.put("value", parse.apply(input));
            }
            catch (final RuntimeException e)
            {
                c.put("error", e.getMessage());
            }
        }
        return result;
    }

    private static InetAddress address(final String literal)
    {
        try
        {
            return InetAddress.getByName(literal);
        }
        catch (UnknownHostException e)
        {
            throw new IllegalArgumentException(e);
        }
    }

    private static void write(final String name, final ObjectNode root)
    {
        assertThat(GoldenFiles.check(DIR.resolve(name), JSON.writeValueAsString(root) + "\n")).isNull();
    }
}
