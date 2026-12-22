# KY-BRO CI
GitHub Actions tests the 18 workspace packages, checks all targets, and builds the release binary. The 20 jobs use standard hosted runners in this public repository. Runs are temporary.
The upstream Test262 and WPT corpora are stored in third_party/conformance-corpora.tar.gz and unpacked by CI. The localhost TLS fixtures are generated for CI.
The release artifact is Linux x86-64 and uses the system JavaScriptCoreGTK 4.1 library.
