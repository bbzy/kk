# KK curl patch

Runtime sources, build script and license originate from curl 0.4.50 (crates.io
checksum 3a45ee8994e5307cb4c60cfc1c20bf7263ffb771ddc135c9f768a14bcbc15b09).
Unused upstream examples, integration targets and their dev dependencies are not
included. Existing library unit tests are retained.

`lazy-init` permits deferred global initialization on Linux/macOS only when the
runtime advertises CURL_VERSION_THREADSAFE and no legacy OpenSSL setup is needed.
Unknown/older runtimes and legacy OpenSSL builds keep the upstream eager path.
The existing Once and Easy/Multi initialization remain authoritative. Version,
List and Form entry points also initialize before accessing libcurl, so version
queries cannot race the first initialization.

The constructor only probes runtime capability. No HTTP backend, proxy, TLS or
Git configuration behavior is replaced. Other feature sets remain eager.

Thread-safety contract: https://curl.se/libcurl/c/curl_global_init.html
Version-info caveat: https://curl.se/libcurl/c/curl_version_info.html
