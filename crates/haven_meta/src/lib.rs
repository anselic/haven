//! The `.hvmeta` artifact — a Haven native library's serialized form (v1).
//!
//! A `kind = ["lib"]` package does not drive to LLVM. A monomorphizing,
//! whole-program-source-merging compiler cannot pre-compile a library's generic
//! code, and its leaf re-typechecks the whole merged program anyway, so a typed
//! interface would just be recomputed and discarded there. The minimal *correct*
//! artifact is therefore the package's **own source**, loaded at the leaf exactly
//! the way `std` is loaded today.
//!
//! This works only because naming is package-deterministic: given the package
//! name and a module's source, the leaf re-derives byte-identical slugs
//! (`foo.geo$Point`) to what the lib would emit standalone. So v1 stores no typed
//! AST, no signatures, no `DefId` rewriting — just a header and the source blobs.
//!
//! ## What is *not* here (deliberately)
//!
//! No compiled objects, no serialized interface (`MetaItem`/`MetaType`), no
//! reachability pruning, no target triple. Those belong to a future v2 hybrid
//! format (objects + interface so the leaf can skip re-typechecking). [`HavenMeta`]
//! is meant to grow toward it *additively* — an optional interface section and
//! per-item object blobs alongside the existing `modules` source — not by
//! restructuring what is here.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The on-disk format version. Bump on any breaking layout change; [`read`]
/// rejects a mismatch rather than silently misparsing an older/newer artifact.
/// There is no migration machinery — one producer, one consumer, both `havenc`.
///
/// v2 added [`HavenMeta::native`] and [`HavenMeta::link_libs`]: a package's C
/// source and the native libraries it needs, so a consumer can compile and link
/// them without the compiler embedding any of it. Still source, never objects, so
/// the artifact stays target-independent (see [`fingerprint`]).
///
/// v3 added build-script-provided library search paths and raw linker arguments.
/// v4 records direct dependency names for package-scoped import visibility.
pub const FORMAT_VERSION: u32 = 4;

/// A complete `.hvmeta` artifact: a header, the package's own source modules, and
/// its native code (C source + libraries to link).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HavenMeta {
    pub header: Header,
    /// This package's own source modules only. Dependency modules are carried
    /// by their own artifacts and re-resolved when a consumer compiles.
    pub modules: Vec<MetaModule>,
    /// Packages this library may import directly. Consumers still bind the
    /// complete transitive closure, but these names govern this package's own
    /// imports when its source is compiled in a downstream build.
    pub direct_deps: Vec<String>,
    /// C source files this package ships (the `[[c]] files` of its manifest). A
    /// consumer compiles and links these into any program that depends on the
    /// package. Source, not objects: the artifact stays target-independent and the
    /// leaf's own C compiler produces the right code for its target.
    #[serde(default)]
    pub native: Vec<NativeSource>,
    /// Native libraries this package's C needs linked (the `[[c]] libs`), by bare
    /// name — `"m"` becomes `-lm` at the consumer. Recorded here so the consumer
    /// links them transitively without the package knowing who consumes it.
    #[serde(default)]
    pub link_libs: Vec<String>,
    /// Native library directories contributed by the package's pre-build script.
    #[serde(default)]
    pub link_search: Vec<String>,
    /// Extra linker arguments contributed by the package's pre-build script.
    #[serde(default)]
    pub link_args: Vec<String>,
}

/// One C source file a package ships, carried verbatim in its artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeSource {
    /// The file's base name (e.g. `rt.c`), used only to name the temp file the
    /// consumer writes before handing it to the C compiler. Not a path: the
    /// artifact carries no directory layout, exactly as [`MetaModule::key`] avoids
    /// leaking one. Collisions across a package's own files would be a manifest
    /// error upstream, not something this format arbitrates.
    pub name: String,
    /// The file's full C source text.
    pub source: String,
}

/// Identifying metadata for the artifact as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    /// Layout version; see [`FORMAT_VERSION`].
    pub format_version: u32,
    /// The `havenc` that produced this (`env!("CARGO_PKG_VERSION")`), part of the
    /// fingerprint so a compiler upgrade invalidates dependents.
    pub havenc_version: String,
    /// The namespace the leaf must load these modules under, so it re-derives the
    /// same package-anchored slugs the lib would emit standalone.
    pub package_name: String,
    /// A deterministic, location-independent digest of the package (see
    /// [`fingerprint`]); a build tool diffs this to decide whether a dependent
    /// needs rebuilding.
    pub fingerprint: [u8; 32],
}

/// One of the package's own source modules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaModule {
    /// The module's package-root-relative key, forward-slashed — never an
    /// absolute filesystem path, or the artifact would leak the checkout location
    /// and defeat reproducibility. E.g. `geo.hv`, `dsp/osc.hv`.
    pub key: String,
    /// The module's full `.hv` source text.
    pub source: String,
    /// True for the lib root module (`lib.hv`), which slugs to the bare package
    /// name. Recorded now because it is cheap here and annoying to reconstruct at
    /// the leaf.
    pub is_root: bool,
}

/// A deterministic, location- and order-independent digest of a package.
///
/// Hashes the package name, the producing `havenc` version, every module's
/// `(key, source)` **sorted by key**, every native source's `(name, source)`
/// **sorted by name**, and native link configuration in declared order — so
/// import order cannot change the result, but linker order (which can matter)
/// does. Build-script paths can make a v3 artifact host-local; that is deliberate,
/// because they name native output produced for this host and target.
///
/// The native code participates because a consumer links it: two libraries that
/// differ only in their C, or only in a `-l` they request, must not fingerprint
/// alike, or a stale-dependency check would miss the change and link the old code.
///
/// Every field is length-prefixed before hashing, so no two distinct inputs can
/// serialize to the same byte stream (a source containing the delimiter can't
/// be confused with a field boundary).
pub fn fingerprint(
    package_name: &str,
    havenc_version: &str,
    modules: &[MetaModule],
    direct_deps: &[String],
    native: &[NativeSource],
    link_libs: &[String],
    link_search: &[String],
    link_args: &[String],
) -> [u8; 32] {
    fn feed(h: &mut Sha256, bytes: &[u8]) {
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    let mut sorted: Vec<&MetaModule> = modules.iter().collect();
    sorted.sort_by(|a, b| a.key.cmp(&b.key));
    let mut sorted_native: Vec<&NativeSource> = native.iter().collect();
    sorted_native.sort_by(|a, b| a.name.cmp(&b.name));

    let mut h = Sha256::new();
    feed(&mut h, package_name.as_bytes());
    feed(&mut h, havenc_version.as_bytes());
    feed(&mut h, &(sorted.len() as u64).to_le_bytes());
    for m in sorted {
        feed(&mut h, m.key.as_bytes());
        feed(&mut h, m.source.as_bytes());
    }
    let mut sorted_deps: Vec<&String> = direct_deps.iter().collect();
    sorted_deps.sort();
    feed(&mut h, &(sorted_deps.len() as u64).to_le_bytes());
    for dep in sorted_deps { feed(&mut h, dep.as_bytes()); }
    feed(&mut h, &(sorted_native.len() as u64).to_le_bytes());
    for n in sorted_native {
        feed(&mut h, n.name.as_bytes());
        feed(&mut h, n.source.as_bytes());
    }
    feed(&mut h, &(link_libs.len() as u64).to_le_bytes());
    for lib in link_libs {
        feed(&mut h, lib.as_bytes());
    }
    feed(&mut h, &(link_search.len() as u64).to_le_bytes());
    for path in link_search {
        feed(&mut h, path.as_bytes());
    }
    feed(&mut h, &(link_args.len() as u64).to_le_bytes());
    for arg in link_args {
        feed(&mut h, arg.as_bytes());
    }
    h.finalize().into()
}

/// Why reading a `.hvmeta` failed.
#[derive(Debug)]
pub enum MetaError {
    Io(std::io::Error),
    /// The bytes are not a well-formed artifact (truncated, corrupt, or a wildly
    /// different layout).
    Decode(Box<bincode::ErrorKind>),
    /// The artifact's `format_version` is not the one this build understands.
    VersionMismatch { found: u32, expected: u32 },
}

impl std::fmt::Display for MetaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MetaError::Io(e) => write!(f, "{}", e),
            MetaError::Decode(e) => write!(f, "malformed .hvmeta artifact: {}", e),
            MetaError::VersionMismatch { found, expected } => write!(
                f,
                ".hvmeta format version {} is not supported by this havenc (expects {}); \
                 recompile the library",
                found, expected
            ),
        }
    }
}

impl std::error::Error for MetaError {}

/// Serialize `meta` to `path` (conventionally `<output>.hvmeta`).
pub fn write(path: &Path, meta: &HavenMeta) -> Result<(), MetaError> {
    let bytes = bincode::serialize(meta).map_err(MetaError::Decode)?;
    std::fs::write(path, bytes).map_err(MetaError::Io)
}

/// Read and validate a `.hvmeta` from `path`, rejecting a format-version mismatch.
pub fn read(path: &Path) -> Result<HavenMeta, MetaError> {
    let bytes = std::fs::read(path).map_err(MetaError::Io)?;
    // Read the stable header prefix first. An older layout may not deserialize
    // as this version's full struct, but should still report its version clearly.
    let header: Header = bincode::deserialize_from(&mut std::io::Cursor::new(&bytes))
        .map_err(MetaError::Decode)?;
    if header.format_version != FORMAT_VERSION {
        return Err(MetaError::VersionMismatch {
            found: header.format_version,
            expected: FORMAT_VERSION,
        });
    }
    let meta: HavenMeta = bincode::deserialize(&bytes).map_err(MetaError::Decode)?;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(modules: Vec<MetaModule>) -> HavenMeta {
        let fp = fingerprint("foo", "0.1.0", &modules, &[], &[], &[], &[], &[]);
        HavenMeta {
            header: Header {
                format_version: FORMAT_VERSION,
                havenc_version: "0.1.0".into(),
                package_name: "foo".into(),
                fingerprint: fp,
            },
            modules,
            direct_deps: vec![],
            native: vec![],
            link_libs: vec![],
            link_search: vec![],
            link_args: vec![],
        }
    }

    fn mods_a() -> Vec<MetaModule> {
        vec![
            MetaModule { key: "lib.hv".into(), source: "pub fn a() -> i32 { return 1; }".into(), is_root: true },
            MetaModule { key: "geo.hv".into(), source: "pub struct Point { x: i32 }".into(), is_root: false },
        ]
    }

    fn native_a() -> Vec<NativeSource> {
        vec![
            NativeSource { name: "rt.c".into(), source: "void rt(void) {}".into() },
            NativeSource { name: "env.c".into(), source: "int env(void) { return 0; }".into() },
        ]
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("hvmeta_rt_{}.hvmeta", std::process::id()));
        let mut meta = sample(mods_a());
        meta.native = native_a();
        meta.link_libs = vec!["m".into()];
        meta.link_search = vec!["/native/lib".into()];
        meta.link_args = vec!["-pthread".into()];
        write(&path, &meta).unwrap();
        let back = read(&path).unwrap();
        assert_eq!(meta, back);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fingerprint_is_order_independent() {
        // module and native-source order do not matter; only content does.
        let mut reordered = mods_a();
        reordered.reverse();
        let mut native_reordered = native_a();
        native_reordered.reverse();
        assert_eq!(
            fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &["m".into()], &[], &[]),
            fingerprint("foo", "0.1.0", &reordered, &[], &native_reordered, &["m".into()], &[], &[]),
        );
    }

    #[test]
    fn fingerprint_changes_with_content() {
        let base = fingerprint("foo", "0.1.0", &mods_a(), &[], &[], &[], &[], &[]);
        let mut changed = mods_a();
        changed[0].source.push_str(" // tweak");
        assert_ne!(base, fingerprint("foo", "0.1.0", &changed, &[], &[], &[], &[], &[]));
        // name and compiler version both participate
        assert_ne!(base, fingerprint("bar", "0.1.0", &mods_a(), &[], &[], &[], &[], &[]));
        assert_ne!(base, fingerprint("foo", "0.2.0", &mods_a(), &[], &[], &[], &[], &[]));
        assert_ne!(base, fingerprint("foo", "0.1.0", &mods_a(), &["core".into()], &[], &[], &[], &[]));
    }

    #[test]
    fn fingerprint_changes_with_native_code() {
        // a lib that differs only in its C source, or only in a `-l` it requests,
        // must not fingerprint identically - else a stale-dep check links old code.
        let base = fingerprint("foo", "0.1.0", &mods_a(), &[], &[], &[], &[], &[]);
        assert_ne!(base, fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &[], &[], &[]));

        let with_native = fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &[], &[], &[]);
        let mut tweaked = native_a();
        tweaked[0].source.push_str(" /* tweak */");
        assert_ne!(with_native, fingerprint("foo", "0.1.0", &mods_a(), &[], &tweaked, &[], &[], &[]));

        // a changed link-lib set participates too
        assert_ne!(with_native, fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &["m".into()], &[], &[]));
        assert_ne!(with_native, fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &[], &["lib".into()], &[]));
        assert_ne!(with_native, fingerprint("foo", "0.1.0", &mods_a(), &[], &native_a(), &[], &[], &["archive.a".into()]));
    }

    #[test]
    fn read_rejects_version_mismatch() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("hvmeta_ver_{}.hvmeta", std::process::id()));
        let mut meta = sample(mods_a());
        meta.header.format_version = FORMAT_VERSION + 1;
        // write raw (bypassing the version check, which only `read` performs)
        std::fs::write(&path, bincode::serialize(&meta).unwrap()).unwrap();
        assert!(matches!(read(&path), Err(MetaError::VersionMismatch { .. })));
        let _ = std::fs::remove_file(&path);
    }
}
