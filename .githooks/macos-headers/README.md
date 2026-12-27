# Stand-in macOS headers

ring compiles C for its build script, and Linux has no macOS SDK, so the
pre-push hook's macOS clippy builds that C with clang and these
headers: just enough declarations for ring's code to compile. The objects
are only checked, never linked or shipped; CI builds macOS for real on a
Mac.
