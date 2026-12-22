// KYVELIX-W287A — Windows (COFF) link shim for BoringSSL's fiat P-256 ADX
// entry points. Compiled and linked by crates/kyvelix/build.rs for
// x86_64-pc-windows-gnu targets ONLY; on ELF/Mach-O targets the real assembly
// provides these symbols and defining them here would be a duplicate.
//
// Root cause (verified W287A, source-pinned):
//
//   third_party/boringssl/third_party/fiat/p256_64.h calls fiat_p256_adx_mul /
//   fiat_p256_adx_sqr from fiat_p256_mul / fiat_p256_square whenever
//   `!defined(OPENSSL_NO_ASM) && defined(__GNUC__) && defined(__x86_64__)` —
//   all true under MinGW GCC, with a runtime BMI1/BMI2/ADX CPU check guarding
//   the call. The definitions live in
//   third_party/fiat/asm/fiat_p256_adx_{mul,sqr}.S, which are (a) self-gated
//   to `defined(__APPLE__) || defined(__ELF__)` — empty translation units on
//   COFF — and (b) only listed in CMake's GNU-as branch (BCM_SOURCES_ASM in
//   gen/sources.cmake); the Windows build takes the NASM branch
//   (CMakeLists.txt: `if(WIN32 AND CMAKE_SYSTEM_PROCESSOR MATCHES ...)` →
//   OPENSSL_NASM → BCM_SOURCES_NASM), so the symbols are never defined and
//   the final link dies on `undefined symbol: fiat_p256_adx_mul` /
//   `fiat_p256_adx_sqr` referenced by bcm.c.obj. This is an upstream
//   BoringSSL gap (chromium-stable @ed22bbb42a36, Chrome 131 — the vendored
//   tree is byte-identical per PATCHES.md): upstream's Windows path is
//   MSVC/clang-cl, where `__GNUC__` is undefined and the fast path is
//   compiled out. The proper fix belongs in third_party/boringssl (gate the
//   p256_64.h fast path on `defined(__ELF__) || defined(__APPLE__)` to match
//   the .S files' own gate, or add COFF assembly).
//
//   Note the symbol names must stay UNPREFIXED: third_party/boringssl/build.rs
//   rewrites every global symbol it finds via `nm` to `kyv_bsl_*`, but COFF
//   `nm` prints undefined symbols without an address column, so its
//   two-field-per-line parser skips them and bcm.c.obj keeps referencing the
//   bare names (verified: `nm` on the built archive still shows
//   `U fiat_p256_adx_mul`).
//
// This shim defines the two symbols as forwarders to the header's own
// reference C implementation — the exact code that runs on CPUs without
// BMI1/BMI2/ADX — selected by defining OPENSSL_NO_ASM around the include.
// Results are identical to the ADX assembly; only instruction selection
// differs (no semantic change, no behavioural change on any target).

#define OPENSSL_NO_ASM 1
#include "third_party/fiat/p256_64.h"
#undef OPENSSL_NO_ASM

void fiat_p256_adx_mul(uint64_t* out1, const uint64_t* arg1,
                       const uint64_t* arg2) {
  fiat_p256_mul(out1, arg1, arg2);
}

void fiat_p256_adx_sqr(uint64_t* out1, const uint64_t* arg1) {
  fiat_p256_square(out1, arg1);
}