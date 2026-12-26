package com.ethlo.r7.util;

import java.time.Duration;
import java.util.Collection;
import java.util.HashSet;
import java.util.List;
import java.util.Objects;
import java.util.Set;
import java.util.regex.Pattern;
import java.util.regex.PatternSyntaxException;

import com.ethlo.r7.api.TextValues;
import com.ethlo.r7.config.ConfigMessages;
import com.ethlo.r7.config.model.DataSize;
import com.ethlo.r7.validation.ValidationResult;

public class ValidatorUtils
{
    private final ValidationResult result;
    private final Set<String> sensitive = new HashSet<>();

    public ValidatorUtils(final ValidationResult result)
    {
        this.result = result;
    }

    /**
     * Marks settings whose value a message never repeats: a secret, or a pattern that matches
     * one. Config errors reach stderr and the logs, and a value often comes from an environment
     * variable that holds a credential.
     */
    public ValidatorUtils sensitive(final String... properties)
    {
        this.sensitive.addAll(List.of(properties));
        return this;
    }

    public ValidatorUtils ifValid(final Runnable block)
    {
        if (!this.result.hasErrors())
        {
            block.run();
        }
        return this;
    }

    /**
     * Ensures the property exists in the configuration (is not null).
     * If it is a String, an empty string ("") IS allowed.
     */
    public ValidatorUtils required(final String property, final Object value)
    {
        if (value == null)
        {
            this.result.addError(property, "'" + property + "' is required");
        }
        return this;
    }

    /**
     * Ensures the property exists AND contains actual text.
     * Fails on null, "", and "   ".
     */
    public ValidatorUtils notBlank(final String property, final String value)
    {
        // We can safely reuse .required() for the null check
        this.required(property, value);

        if (value != null && value.isBlank())
        {
            this.result.addError(property, "'" + property + "' cannot be blank");
        }
        return this;
    }

    /**
     * Refuses a list that holds an empty entry (a bare {@code -} or {@code null}), which would
     * otherwise reach the filter or predicate as a null it cannot use.
     *
     * @param what what an entry holds, such as "an origin"
     */
    public ValidatorUtils noEmptyEntries(final String property, final Collection<?> values, final String what)
    {
        if (values != null && values.stream().anyMatch(Objects::isNull))
        {
            this.result.addError(property, "holds an empty entry: give " + what + ", or remove the entry");
        }
        return this;
    }

    public ValidationResult results()
    {
        return result;
    }

    public void notEmpty(String property, List<?> value)
    {
        if (value == null || value.isEmpty())
        {
            result.addError(property, "'" + property + "' cannot be an empty list");
        }
    }

    public void invalid(String property, Object value, String message)
    {
        result.addError(property, value == null || REDACTED.equals(value) || this.sensitive.contains(property) ? message : message + ", got " + quoted(value));
    }

    public ValidatorUtils requirePositive(String property, Integer value)
    {
        if (value == null || value <= 0L)
        {
            result.addError(property, "'" + property + "' must be a positive integer value, got: " + ConfigMessages.quote(value));
        }
        return this;
    }

    public ValidatorUtils requirePositive(String property, Long value)
    {
        if (value == null || value <= 0L)
        {
            result.addError(property, "'" + property + "' must be a positive integer value, got: " + ConfigMessages.quote(value));
        }
        return this;
    }

    public ValidatorUtils requirePositive(String property, Duration value)
    {
        if (value == null || value.compareTo(Duration.ZERO) < 1)
        {
            return requirePositive(property, value, Duration.ofDays(1));
        }
        return this;
    }

    public ValidatorUtils requirePositive(String property, Duration value, Duration max)
    {
        if (value == null || value.compareTo(Duration.ZERO) <= 0)
        {
            result.addError(property, "'" + property + "' must be a positive duration, got: " + ConfigMessages.quote(value));
        }
        else
        {
            atMost(property, value, max);
        }
        return this;
    }

    /**
     * Rejects a duration longer than {@code max}. A {@code null} value is not reported here.
     */
    public ValidatorUtils atMost(String property, Duration value, Duration max)
    {
        if (value != null && value.compareTo(max) > 0)
        {
            result.addError(property, "'" + property + "' exceeds maximum allowed duration of " + ConfigMessages.quote(max) + ", got: " + ConfigMessages.quote(value));
        }
        return this;
    }

    /**
     * The longest duration an {@code int} count of milliseconds can hold, about 24.8 days. Socket
     * timeouts and the upstream client's TTL, max request time and read timeout all take their
     * value in that form.
     */
    public static final Duration MAX_INT_MILLIS = Duration.ofMillis(Integer.MAX_VALUE);

    /**
     * Rejects a duration that will be handed on as an {@code int} count of milliseconds but does
     * not fit one. Without this the value passes validation and the conversion then throws
     * {@code ArithmeticException} while the server or a route's proxy client is being built: a
     * stack trace at startup, or a hot reload refused with a message that names no field. The
     * bound is {@link #MAX_INT_MILLIS}, the same one {@code Math.toIntExact} applies there.
     * A {@code null} value is not reported here.
     */
    public ValidatorUtils fitsIntMillis(final String property, final Duration value)
    {
        if (value != null && value.compareTo(MAX_INT_MILLIS) > 0)
        {
            result.addError(property, "'" + property + "' must not exceed " + MAX_INT_MILLIS.toMillis() + "ms (about "
                    + MAX_INT_MILLIS.toDays() + " days), but was " + ConfigMessages.quote(value)
                    + ". It is passed on as an int number of milliseconds; use " + MAX_INT_MILLIS.toDays() + "d or less.");
        }
        return this;
    }

    public ValidatorUtils requirePositive(String property, DataSize value)
    {
        if (value == null || value.bytes() <= 0)
        {
            result.addError(property, "'" + property + "' must be a positive data size, got: " + ConfigMessages.quote(value));
        }
        return this;
    }

    /**
     * Rejects a value that a filter would later refuse to store as a header, cookie, or query
     * parameter: any character above ISO-8859-1, DEL, or a C0 control character other than tab
     * (this includes CR and LF, which would otherwise allow header/response splitting).
     * <p>
     * Filters set values like this on every matching request via {@code TextValues.requireStorable},
     * which throws rather than returning a boolean. Catching an unstorable value here, at config
     * validation time, turns a per-request 500 into a startup error that names the offending field.
     * A {@code null} value is not reported here; use {@link #required(String, Object)} for that.
     */
    public ValidatorUtils safeHeaderText(final String property, final String value)
    {
        if (value == null)
        {
            return this;
        }
        final int[] characters = value.codePoints().toArray();
        for (int i = 0; i < characters.length; i++)
        {
            final int character = characters[i];
            if (character > TextValues.MAX_STORABLE || character == 0x7F || (character < 0x20 && character != '\t'))
            {
                invalid(property, value, String.format(
                        "character U+%04X at index %d cannot appear in an HTTP header, cookie, or query "
                                + "parameter value; use printable ISO-8859-1 text", character, i));
                return this;
            }
        }
        return this;
    }

    /**
     * Rejects a value the journal cannot record: any character above ISO-8859-1.
     * <p>
     * For configuration the gateway copies into every exchange's journal attributes itself —
     * a route id, a target URL. The attribute containers refuse such a value when it is set,
     * and they are set in the completion listener, after the response has gone: a route id
     * outside ISO-8859-1 therefore served every request and journaled none of them to the end,
     * with one log line per request and nothing at startup. Catching it here turns that into a
     * startup error that names the field.
     */
    public ValidatorUtils journalText(final String property, final String value)
    {
        if (value == null)
        {
            return this;
        }
        final int[] characters = value.codePoints().toArray();
        for (int i = 0; i < characters.length; i++)
        {
            if (characters[i] > TextValues.MAX_STORABLE)
            {
                invalid(property, value, String.format(
                        "character U+%04X at index %d is outside ISO-8859-1; this value is recorded in the journal, "
                                + "which stores ISO-8859-1 text only (percent-encode it, or use an ASCII name)",
                        characters[i], i));
                return this;
            }
        }
        return this;
    }

    /**
     * Characters permitted in an HTTP token (RFC 9110 §5.6.2) beyond letters and digits.
     */
    private static final String TOKEN_SPECIALS = "!#$%&'*+-.^_`|~";

    /**
     * Rejects a header or cookie name that is not a valid HTTP token: letters, digits, and
     * {@code !#$%&'*+-.^_`|~} only. Unlike {@link #safeHeaderText}, this also rejects spaces,
     * colons, and other structurally invalid characters that {@code HttpString.tryFromString}
     * would otherwise accept, producing a malformed header line at request time.
     */
    public ValidatorUtils httpToken(final String property, final String value)
    {
        if (value == null)
        {
            return this;
        }
        if (value.isEmpty())
        {
            invalid(property, value, "must not be empty; an HTTP token requires at least one character");
            return this;
        }
        final int[] characters = value.codePoints().toArray();
        for (int i = 0; i < characters.length; i++)
        {
            final int character = characters[i];
            final boolean isTokenChar = (character >= 'a' && character <= 'z')
                    || (character >= 'A' && character <= 'Z')
                    || (character >= '0' && character <= '9')
                    || TOKEN_SPECIALS.indexOf(character) >= 0;
            if (!isTokenChar)
            {
                invalid(property, value, String.format(
                        "character '%s' at index %d is not a valid HTTP token character; "
                                + "names may only contain letters, digits, and !#$%%&'*+-.^_`|~",
                        Character.toString(character), i));
                return this;
            }
        }
        return this;
    }

    /**
     * Rejects a value containing the given character, e.g. a {@code ;} in a cookie attribute,
     * which would otherwise let a config value inject additional {@code Set-Cookie} attributes
     * when the header is built by string concatenation.
     */
    public ValidatorUtils excludesChar(final String property, final String value, final char forbidden, final String reason)
    {
        if (value != null && value.indexOf(forbidden) >= 0)
        {
            invalid(property, value, reason);
        }
        return this;
    }

    public ValidatorUtils requiredRegexp(String property, String expression)
    {
        notBlank(property, expression);

        if (expression != null && !expression.isBlank())
        {
            try
            {
                Pattern.compile(expression);
            }
            catch (final PatternSyntaxException e)
            {
                // The parser's description can quote the pattern (a property or group name), so a
                // sensitive pattern gets none of it
                result.addError(property, this.sensitive.contains(property)
                        ? "the pattern is not a valid regular expression"
                        : "'" + expression + "' is not a valid regular expression: " + e.getDescription());
            }
        }
        return this;
    }

    public ValidatorUtils validRegexReplacement(final String property, final String regexp, final String replacement)
    {
        // Skip if base values are missing or invalid; required() and requiredRegexp() will catch those.
        if (regexp == null || regexp.isBlank() || replacement == null)
        {
            return this;
        }

        try
        {
            final int groupCount = Pattern.compile(regexp).matcher("").groupCount();
            final Pattern dummyPattern = Pattern.compile("^" + "()".repeat(groupCount));
            dummyPattern.matcher("").replaceAll(replacement);
        }
        catch (final java.util.regex.PatternSyntaxException ignored)
        {
            // The regex itself is broken. Let requiredRegexp() report this error.
        }
        catch (final IndexOutOfBoundsException | IllegalArgumentException e)
        {
            this.result.addError(property, "Invalid replacement pattern or capture group reference: " + e.getMessage());
        }

        return this;
    }

    /**
     * The value to pass to {@link #invalid} for a secret, which the message must not repeat.
     */
    public static final String REDACTED = "<redacted>";

    private static String quoted(final Object value)
    {
        return value instanceof CharSequence ? "'" + value + "'" : ConfigMessages.quote(value);
    }
}
