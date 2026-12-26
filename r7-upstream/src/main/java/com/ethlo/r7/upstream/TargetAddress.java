package com.ethlo.r7.upstream;

import java.net.URI;

/**
 * Where a target URL sends requests: the host and port to connect to, whether over TLS, the path
 * prepended to every forwarded request target, and the {@code Host} header sent when the
 * client's is not preserved.
 *
 * @param host       the URL's host, an IPv6 address in brackets
 * @param port       the URL's port, or 443 for https and 80 for http
 * @param secure     whether the scheme is https, in any case
 * @param basePath   the URL's raw path; empty for none or {@code /}
 * @param hostHeader the host, with the port only when the URL names one
 */
public record TargetAddress(String host, int port, boolean secure, String basePath, String hostHeader)
{
    public static TargetAddress of(final URI uri)
    {
        final String host = uri.getHost();
        final boolean secure = "https".equalsIgnoreCase(uri.getScheme());
        final int port = uri.getPort() != -1 ? uri.getPort() : (secure ? 443 : 80);
        final String path = uri.getRawPath();
        final String basePath = path == null || path.equals("/") ? "" : path;
        final String hostHeader = uri.getPort() != -1 ? host + ":" + port : host;
        return new TargetAddress(host, port, secure, basePath, hostHeader);
    }
}
