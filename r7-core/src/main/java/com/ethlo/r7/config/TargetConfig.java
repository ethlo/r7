package com.ethlo.r7.config;

import java.net.URI;
import java.util.StringJoiner;

import com.ethlo.r7.doc.Description;
import com.ethlo.r7.doc.FormatPattern;
import com.ethlo.r7.util.ValidatorUtils;
import com.ethlo.r7.validation.ValidatableConfig;
import com.ethlo.r7.validation.ValidationResult;

@Description("An individual backend server.")
public record TargetConfig(
        @Description("The target URL (Must start with http:// or https://).")
        @FormatPattern("^https?://.*$") String url) implements ValidatableConfig
{
    @Override
    public void validate(final ValidationResult result)
    {
        final ValidatorUtils validator = new ValidatorUtils(result).required("url", this.url());

        // Never sent upstream, and recorded in the journal as gateway.target: refused, and not repeated
        if (this.url() != null && !UrlHosts.redacted(this.url()).equals(this.url()))
        {
            validator.invalid("url", UrlHosts.redacted(this.url()), "Target URL must not hold user info (user:password@): r7 never sends it; set credentials with InjectBasicAuth");
            return;
        }

        // Journaled as gateway.target on every proxied exchange.
        validator.journalText("url", this.url());

        if (this.url() != null && !this.url().isBlank())
        {
            try
            {
                final URI uri = URI.create(this.url());

                if (uri.getScheme() == null || (!uri.getScheme().equalsIgnoreCase("http") && !uri.getScheme().equalsIgnoreCase("https")))
                {
                    validator.invalid("url", this.url(), "Target URL must begin with 'http://' or 'https://'");
                }

                if (uri.getHost() == null)
                {
                    validator.invalid("url", this.url(), "Target URL must contain a valid host");
                }
                else if (UrlHosts.problem(uri.getHost()) != null)
                {
                    validator.invalid("url", this.url(), "Target URL " + UrlHosts.problem(uri.getHost()));
                }
            }
            catch (final IllegalArgumentException e)
            {
                validator.invalid("url", this.url(), "Invalid URL format");
            }
        }
    }

    @Override
    public String toString()
    {
        return new StringJoiner(", ", TargetConfig.class.getSimpleName() + "[", "]")
                .add("url='" + this.url() + "'")
                .toString();
    }
}