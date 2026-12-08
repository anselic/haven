use super::*;

#[test]
fn extraction_builds_a_renderer_independent_module_model() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("math.hv");
    std::fs::write(
            &path,
            "/// Package arithmetic.\n\n/// Return the supplied value.\npub fn identity(value: i32) -> i32 { return value; }\n\nfn hidden() {}\n",
        )
        .unwrap();
    let source = SourceFile {
        title: "sample/math".to_string(),
        file: path,
        package: Some("sample".to_string()),
    };

    let module = extract_module(&source).unwrap();

    assert_eq!(module.title, "sample/math");
    assert_eq!(module.docs.as_deref(), Some("Package arithmetic."));
    assert_eq!(module.items.len(), 1);
    assert_eq!(module.items[0].kind, ItemKind::Function);
    assert_eq!(module.items[0].name, "identity");
    assert_eq!(
        module.items[0].signature.as_deref(),
        Some("fn identity(value: i32) -> i32")
    );
    assert_eq!(
        module.items[0].docs.as_deref(),
        Some("Return the supplied value.")
    );
}

#[test]
fn trait_impls_are_grouped_apart_from_inherent_methods() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("point.hv");
    std::fs::write(
        &path,
        r#"
pub struct Point<T> {
    x: T,
    pub fn new(x: T) -> Point<T> = Point { x }
}

extend Point<T> {
    pub fn value(*self) -> T = self.x
    fn helper(*self) {}
}

extend Point<T>: Display where T: Display {
    fn display(*self) -> String = self.x.display()
}

/// Copies the coordinate.
extend Point<T>: Clone where T: Clone {
    fn clone(*self) -> Point<T> = Point { x: self.x.clone() }
}

extend Point<T> where T: Clone {
    /// A copy of the coordinate.
    pub fn x_cloned(*self) -> T with [] = self.x.clone()
}

pub struct Marker {}
extend Marker: Clone {
    fn clone(*self) -> Marker = Marker {}
}
"#,
    )
    .unwrap();
    let module = extract_module(&SourceFile {
        title: "sample/point".to_string(),
        file: path,
        package: Some("sample".to_string()),
    })
    .unwrap();
    let point = &module.items[0];
    // inline and `extend Point` methods together, private ones left out
    let methods: Vec<&str> = point.methods().map(|m| m.name.as_str()).collect();
    assert_eq!(methods, ["new", "value", "x_cloned"]);
    // an inherent `where` block shows its clause, before the effect clause
    assert_eq!(
        point.methods().nth(2).unwrap().signature,
        "fn x_cloned(*self) -> T where T: Clone with []"
    );
    assert_eq!(point.methods().nth(1).unwrap().signature, "fn value(*self) -> T");
    let impls: Vec<(&str, Option<&str>, Option<&str>)> = point
        .trait_impls
        .iter()
        .map(|imp| {
            (
                imp.trait_name.as_str(),
                imp.where_clause.as_deref(),
                imp.docs.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        impls,
        [
            ("Display", Some("where T: Display"), None),
            ("Clone", Some("where T: Clone"), Some("Copies the coordinate.")),
        ]
    );
    assert_eq!(point.trait_impls[0].methods[0].name, "display");

    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("sample".to_string()),
        modules: vec![module],
    };
    let markdown_dir = temp.path().join("markdown");
    render_markdown(&docs, &markdown_dir).unwrap();
    let markdown = std::fs::read_to_string(markdown_dir.join("sample/point.md")).unwrap();
    assert!(markdown.contains("### Methods\n\n#### `new`"));
    assert!(markdown.contains(
        "### Trait impls\n\n#### `Display`\n\n`where T: Display`\n\n##### `display`"
    ));
    assert!(!markdown.contains("Extended"));

    let html_dir = temp.path().join("html");
    render_html(&docs, &html_dir).unwrap();
    let html = std::fs::read_to_string(html_dir.join("sample/point.html")).unwrap();
    assert!(html.contains("<h3 id=\"Point.methods\">Methods</h3>"));
    assert!(html.contains("<h3 id=\"Point.traits\">Trait impls</h3>"));
    assert!(html.contains(
        "<dt id=\"Point.Display\"><a class=\"self\" href=\"#Point.Display\"><b>Display</b> <span class=\"k\">where</span> T: Display</a></dt>"
    ));
    assert!(html.contains("<dt id=\"Point.Display.display\">"));
    assert!(html.contains("<p>Copies the coordinate.</p>"));
    assert!(html.contains(
        "<b>x_cloned</b>(*self) -&gt; T <span class=\"k\">where</span> T: Clone</a><span class=\"tag rt\">with []</span>"
    ));
    assert!(html.contains(
        "<a href=\"#Point.traits\">Trait impls</a>: <a href=\"#Point.Display\">Display</a>, <a href=\"#Point.Clone\">Clone</a>"
    ));
    assert!(!html.contains("Extended"));
    // a type with only trait impls is listed with the trait names
    assert!(html.contains(
        "<b>Marker</b></a> <small>: Clone</small></dt>"
    ));
    let search = std::fs::read_to_string(html_dir.join("search-index.js")).unwrap();
    assert!(search.contains("\"sample/point.html#Point.Display.display\""));
    assert!(!search.contains("Marker.Clone"));
}

#[test]
fn html_renderer_writes_a_portable_safe_static_site() {
    let temp = tempfile::tempdir().unwrap();
    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("audio".to_string()),
        modules: vec![ModuleDoc {
            title: "audio/math".to_string(),
            docs: Some(
                "Use **carefully**. <script>alert('no')</script> [unsafe](javascript:alert(1))"
                    .to_string(),
            ),
            reexports: Vec::new(),
            imports: Vec::new(),
            reexported_from: None,
            folder: false,
            items: vec![ItemDoc {
                kind: ItemKind::Function,
                name: "identity".to_string(),
                generics: String::new(),
                signature: Some("fn identity(value: i32) -> i32".to_string()),
                effects: None,
                docs: None,
                groups: Vec::new(),
                trait_impls: Vec::new(),
                origin: None,
            }],
        }],
    };

    // an older havendoc's layout, which this run must clean up
    std::fs::create_dir_all(temp.path().join("assets/fonts")).unwrap();
    std::fs::write(temp.path().join("assets/fonts/OFL.txt"), "old").unwrap();
    std::fs::write(temp.path().join("assets/style.css"), "old").unwrap();
    std::fs::create_dir_all(temp.path().join("audio")).unwrap();
    std::fs::write(temp.path().join("audio/index.html"), "old").unwrap();

    render_html(&docs, temp.path()).unwrap();

    assert!(temp.path().join("index.html").is_file());
    assert!(!temp.path().join("audio/index.html").exists());
    assert!(!temp.path().join("assets").exists());
    assert_eq!(
        std::fs::read_to_string(temp.path().join("style.css")).unwrap(),
        HTML_STYLE
    );
    // no web fonts, no rounded cards
    assert!(!HTML_STYLE.contains("@font-face"));
    assert!(!HTML_STYLE.contains("border-radius"));
    let search_index = std::fs::read_to_string(temp.path().join("search-index.js")).unwrap();
    assert!(search_index.contains("[\"audio/math\",\"module\",\"audio/math.html\"]"));
    assert!(search_index.contains(
        "[\"audio/math::identity\",\"function\",\"audio/math.html#identity\"]"
    ));

    let module = std::fs::read_to_string(temp.path().join("audio/math.html")).unwrap();
    assert!(!module.contains("{{"));
    assert!(module.contains("href=\"../style.css\""));
    // search is an optional script; the page has no search markup of its own
    assert!(module.contains("<script src=\"../search.js\" data-root=\"../\" defer></script>"));
    assert!(!module.contains("<dialog"));
    assert!(!module.contains("<button"));
    assert!(module.contains("<header>\n<span><a href=\"../index.html\">audio</a> / math</span>"));
    assert!(module.contains("<h1>Module <code>audio/math</code></h1>"));
    assert!(module.contains("<dt id=\"identity\"><a class=\"self\" href=\"#identity\">"));
    assert!(module.contains(&format!(
        "<footer>haven {v}, havendoc {v}</footer>",
        v = env!("CARGO_PKG_VERSION")
    )));
    assert!(module.contains("<strong>carefully</strong>"));
    assert!(module.contains("&lt;script&gt;alert('no')&lt;/script&gt;"));
    assert!(!module.contains("<script>"));
    assert!(!module.contains("javascript:"));
    for telltale in ["Docs", "Open module", "eyebrow", "Generated by", "sidebar"] {
        assert!(!module.contains(telltale), "{telltale}");
    }

    let landing = std::fs::read_to_string(temp.path().join("index.html")).unwrap();
    assert!(landing.contains("<h1>Package <code>audio</code></h1>"));
    assert!(landing.contains("<a href=\"audio/math.html\">math</a>"));
}

#[test]
fn package_lib_is_the_root_page_in_both_formats() {
    let temp = tempfile::tempdir().unwrap();
    let package_dir = temp.path().join("package");
    std::fs::create_dir_all(package_dir.join("src")).unwrap();
    std::fs::write(
        package_dir.join("vestry.toml"),
        "[project]\nname = \"audio\"\n",
    )
    .unwrap();
    let source_path = package_dir.join("src/lib.hv");
    std::fs::write(
        &source_path,
        "//! # Audio library\n//!\n//! Use **carefully**. <script>bad()</script>\n//!\n//! ```hv\n//! fn play() -> void\n//! ```\npub fn play() {}\n",
    )
    .unwrap();
    std::fs::write(package_dir.join("src/voice.hv"), "pub struct Voice {}\n").unwrap();
    let sources = collect_hv_files(&[package_dir]);
    let source = sources
        .iter()
        .find(|source| source.file == source_path)
        .unwrap();
    let module = extract_module(source).unwrap();
    assert_eq!(module.title, "audio");
    assert!(
        module
            .docs
            .as_deref()
            .unwrap()
            .starts_with("# Audio library")
    );
    assert!(module.items[0].docs.is_none());
    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("audio".to_string()),
        modules: sources
            .iter()
            .map(|source| extract_module(source).unwrap())
            .collect(),
    };
    let out = temp.path().join("site");
    std::fs::create_dir_all(out.join("audio")).unwrap();
    std::fs::write(out.join("audio/lib.html"), "stale").unwrap();
    render_html(&docs, &out).unwrap();
    let root = std::fs::read_to_string(out.join("index.html")).unwrap();
    assert!(root.contains("<h1>Package <code>audio</code></h1>"));
    // the doc's own `#` heading sits below the page heading
    assert!(root.contains("<h2>Audio library</h2>"));
    assert!(root.contains("Use <strong>carefully</strong>."));
    assert!(root.contains("<dt id=\"play\">"));
    assert!(root.contains("&lt;script&gt;bad()&lt;/script&gt;"));
    assert!(root.contains("<a href=\"audio/voice.html\">voice</a>"));
    assert!(!out.join("audio/lib.html").exists());
    assert!(!out.join("audio/index.html").exists());
    let voice = std::fs::read_to_string(out.join("audio/voice.html")).unwrap();
    assert!(voice.contains("<span><a href=\"../index.html\">audio</a> / voice</span>"));
    let search = std::fs::read_to_string(out.join("search-index.js")).unwrap();
    assert!(search.contains("\"index.html#play\""));

    let md_out = temp.path().join("markdown");
    std::fs::create_dir_all(md_out.join("audio")).unwrap();
    std::fs::write(md_out.join("audio/lib.md"), "stale").unwrap();
    render_markdown(&docs, &md_out).unwrap();
    let root_md = std::fs::read_to_string(md_out.join("audio/index.md")).unwrap();
    assert!(root_md.starts_with("# Audio library"));
    assert!(root_md.contains("## `play`"));
    assert!(!md_out.join("audio/lib.md").exists());
}

#[test]
fn package_root_lists_modules_with_summaries_then_reexports() {
    let temp = tempfile::tempdir().unwrap();
    let package_dir = temp.path().join("package");
    let src = package_dir.join("src");
    std::fs::create_dir_all(src.join("fx")).unwrap();
    std::fs::write(package_dir.join("vestry.toml"), "[project]\nname = \"audio\"\n").unwrap();
    std::fs::write(
        src.join("lib.hv"),
        "//! The audio package.\npub import voice { Voice }\npub import self/zeta\nimport alpha\n",
    )
    .unwrap();
    std::fs::write(src.join("voice.hv"), "//! Voices. More text.\npub struct Voice {}\n").unwrap();
    std::fs::write(src.join("zeta.hv"), "//! Last *module*.\n").unwrap();
    std::fs::write(src.join("alpha.hv"), "pub fn a() {}\n").unwrap();
    std::fs::write(src.join("fx/reverb.hv"), "//! Room reverb. Long.\npub fn r() {}\n").unwrap();
    let sources = collect_hv_files(&[package_dir]);
    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("audio".to_string()),
        modules: sources
            .iter()
            .map(|source| extract_module(source).unwrap())
            .collect(),
    };
    let lib = docs.modules.iter().find(|m| m.title == "audio").unwrap();
    assert_eq!(
        lib.reexports,
        vec![
            ImportDoc {
                path: "voice".to_string(),
                symbols: Some(vec!["Voice".to_string()]),
            },
            ImportDoc {
                path: "self/zeta".to_string(),
                symbols: None,
            },
        ]
    );

    let out = temp.path().join("site");
    render_html(&docs, &out).unwrap();
    let root = std::fs::read_to_string(out.join("index.html")).unwrap();
    let at = |needle: &str| root.find(needle).unwrap_or_else(|| panic!("missing {needle}"));
    // docs, then modules, then re-exports
    assert!(at("The audio package.") < at("id=\"modules\""));
    assert!(at("id=\"modules\"") < at("id=\"reexports\""));
    assert!(root.contains(
        "<a href=\"audio/voice.html#Voice\">Voice</a></td><td>from <a href=\"audio/voice.html\">voice</a>"
    ));
    assert!(root.contains("<a href=\"audio/zeta.html\">zeta</a></td><td>module self/zeta"));
    // alphabetical, directories marked, summaries are the first sentence
    assert!(at(">alpha</a>") < at(">fx/</a>"));
    assert!(at(">fx/</a>") < at(">voice</a></td><td>Voices.</td>"));
    assert!(at(">voice</a></td><td>Voices.</td>") < at(">zeta</a></td><td>Last <em>module</em>.</td>"));
    assert!(!root.contains("More text"));
    assert!(!root.contains("no public items"));

    let fx = std::fs::read_to_string(out.join("audio/fx/index.html")).unwrap();
    assert!(fx.contains("<h1>Directory <code>audio/fx/</code></h1>"));
    assert!(fx.contains("<a href=\"../../audio/fx/reverb.html\">reverb</a></td><td>Room reverb.</td>"));
    assert!(!fx.contains("Long."));
}

#[test]
fn package_input_uses_manifest_name_and_src_as_root() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("checkout-name-does-not-matter");
    std::fs::create_dir_all(package.join("src/dsp")).unwrap();
    std::fs::write(
        package.join("vestry.toml"),
        "[project]\nname = \"audio\"\nkind = [\"lib\"]\n",
    )
    .unwrap();
    std::fs::write(package.join("src/lib.hv"), "").unwrap();
    std::fs::write(package.join("src/dsp/osc.hv"), "").unwrap();
    std::fs::write(package.join("build.hv"), "").unwrap();

    let files = collect_hv_files(&[package]);
    let titles: Vec<&str> = files.iter().map(|file| file.title.as_str()).collect();

    assert_eq!(titles, ["audio/dsp/osc", "audio"]);
}

#[test]
fn ordinary_directory_keeps_its_directory_name() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("sources");
    std::fs::create_dir_all(input.join("nested")).unwrap();
    std::fs::write(input.join("root.hv"), "").unwrap();
    std::fs::write(input.join("nested/item.hv"), "").unwrap();

    let files = collect_hv_files(&[input]);
    let titles: Vec<&str> = files.iter().map(|file| file.title.as_str()).collect();

    assert_eq!(titles, ["sources/nested/item", "sources/root"]);
}

#[test]
fn standalone_lib_remains_a_regular_module() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("lib.hv");
    std::fs::write(&path, "pub fn greet() {}\n").unwrap();
    let files = collect_hv_files(&[path]);
    assert_eq!(files[0].title, "lib");
    assert_eq!(files[0].package, None);
    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: None,
        modules: vec![extract_module(&files[0]).unwrap()],
    };
    let out = temp.path().join("site");
    render_markdown(&docs, &out).unwrap();
    assert!(out.join("lib.md").exists());
}

#[test]
fn signatures_print_effect_clauses() {
    // std's own Vec: push_within_capacity is the method real-time code relies on.
    let vec_hv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/std/src/vec.hv");
    let source = SourceFile {
        title: "std/vec".to_string(),
        file: vec_hv,
        package: Some("std".to_string()),
    };
    let module = extract_module(&source).unwrap();
    let vec = module.items.iter().find(|item| item.name == "Vec").unwrap();
    let push = vec
        .methods()
        .find(|m| m.name == "push_within_capacity")
        .unwrap();
    assert_eq!(
        push.signature,
        "fn push_within_capacity(*self, value: T) -> Option<T> without Alloc"
    );
    assert_eq!(push.effects.as_deref(), Some("without Alloc"));
    // a method with no clause has its effects inferred, and prints none
    let grow = vec.methods().find(|m| m.name == "push").unwrap();
    assert_eq!(grow.signature, "fn push(*self, value: T)");
    assert_eq!(grow.effects, None);

    // free functions, externs and trait methods carry their clauses too
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rt.hv");
    std::fs::write(
        &path,
        r#"
pub extern rt_now() -> u64 with []
pub fn log(msg: str) with IO {}
pub trait Tick {
    fn tick(*self) without Alloc
}
"#,
    )
    .unwrap();
    let rt = extract_module(&SourceFile {
        title: "sample/rt".to_string(),
        file: path,
        package: Some("sample".to_string()),
    })
    .unwrap();
    let signatures: Vec<&str> = rt
        .items
        .iter()
        .map(|item| item.signature.as_deref().unwrap())
        .collect();
    assert_eq!(
        signatures,
        [
            "extern rt_now() -> u64 with []",
            "fn log(msg: str) with IO",
            "trait Tick {\n    fn tick(*self) without Alloc\n}",
        ]
    );
    assert_eq!(rt.items[0].effects.as_deref(), Some("with []"));

    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("std".to_string()),
        modules: vec![module],
    };
    let out = temp.path().join("site");
    render_html(&docs, &out).unwrap();
    let html = std::fs::read_to_string(out.join("std/vec.html")).unwrap();
    // in HTML the clause leaves the signature and becomes a tag after it
    assert!(html.contains(
        "<b>push_within_capacity</b>(*self, value: T) -&gt; Option&lt;T&gt;</a><span class=\"tag rt\">without Alloc</span></dt>"
    ));
    assert!(html.contains("<b>push</b>(*self, value: T)</a></dt>"));

    let md = temp.path().join("md");
    render_markdown(&docs, &md).unwrap();
    let markdown = std::fs::read_to_string(md.join("std/vec.md")).unwrap();
    assert!(markdown.contains("fn push_within_capacity(*self, value: T) -> Option<T> without Alloc\n"));
}

#[test]
fn methods_on_undeclared_targets_document_on_their_module() {
    // core's u32 module declares no type, only `extend u32` blocks.
    let u32_hv =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/core/src/numeric/u32.hv");
    let module = extract_module(&SourceFile {
        title: "core/numeric/u32".to_string(),
        file: u32_hv,
        package: Some("core".to_string()),
    })
    .unwrap();
    let u32_item = module.items.iter().find(|item| item.name == "u32").unwrap();
    assert_eq!(u32_item.kind, ItemKind::Extension);
    let inherent: Vec<&str> = u32_item
        .methods()
        .filter(|m| m.signature.ends_with("with []"))
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(
        inherent,
        [
            "count_ones",
            "leading_zeros",
            "trailing_zeros",
            "rotate_left",
            "rotate_right",
            "swap_bytes",
            "reverse_bits",
            "bit_reverse",
            "is_power_of_two",
            "next_power_of_two",
            "log2_floor",
            "log2_ceil",
            "count_zeros",
            "leading_ones",
            "trailing_ones",
            "from_le_bytes",
            "from_be_bytes",
            "to_le_bytes",
            "to_be_bytes",
        ]
    );
    // exactly those 19; Clone, Eq, Ord and FromStr are trait impls
    assert_eq!(u32_item.methods().count(), 19);
    let traits: Vec<&str> = u32_item
        .trait_impls
        .iter()
        .map(|imp| imp.trait_name.as_str())
        .collect();
    assert_eq!(traits, ["Clone", "Eq", "Ord", "FromStr"]);

    // other targets: a slice, a pointer, an imported generic type. A private
    // type declared here keeps its methods out of the docs.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ext.hv");
    std::fs::write(
        &path,
        r#"
/// Slice helpers.
extend [T] {
    pub fn first_or(*self, fallback: T) -> T = fallback
}
extend *T {
    pub fn is_null(self) -> bool = false
}
extend Vec<T> {
    pub fn second(*self) -> T = self.get_cloned(1u64)
}
struct Hidden {}
extend Hidden {
    pub fn secret(*self) {}
}
"#,
    )
    .unwrap();
    let module = extract_module(&SourceFile {
        title: "sample/ext".to_string(),
        file: path,
        package: Some("sample".to_string()),
    })
    .unwrap();
    let names: Vec<&str> = module.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, ["[T]", "*T", "Vec<T>"]);
    assert_eq!(module.items[0].docs.as_deref(), Some("Slice helpers."));

    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("sample".to_string()),
        modules: vec![module],
    };
    let out = temp.path().join("site");
    render_html(&docs, &out).unwrap();
    let html = std::fs::read_to_string(out.join("sample/ext.html")).unwrap();
    assert!(html.contains("<h2 id=\"slice-T\">extend <code>[T]</code></h2>"));
    assert!(html.contains("<h2 id=\"ptr-T\">extend <code>*T</code></h2>"));
    assert!(html.contains("<h2 id=\"Vec-T\">extend <code>Vec&lt;T&gt;</code></h2>"));
    assert!(html.contains("<dt id=\"slice-T.first_or\">"));
    assert!(html.contains("<a href=\"#ptr-T\">extend *T</a>"));
    assert!(!html.contains("secret"));
    let search = std::fs::read_to_string(out.join("search-index.js")).unwrap();
    assert!(search.contains("\"sample/ext.html#Vec-T.second\""));
}

#[test]
fn doc_headings_group_methods() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("buf.hv");
    std::fs::write(
        &path,
        r#"
pub struct Buf {
    len: u64,

    /// Not under any heading.
    pub fn raw(*self) -> u64 = self.len

    /// # Create
    ///
    /// An empty Buf.
    pub fn new() -> Buf = Buf { len: 0u64 }

    /// # Size
    /// How full the buffer is.

    /// The length.
    ///
    /// # Examples
    ///
    /// A heading inside a method's docs is only Markdown.
    pub fn len(*self) -> u64 = self.len
    pub fn is_empty(*self) -> bool = self.len == 0u64

    /// # Internal
    fn helper(*self) {}

    /// # Iter
    pub fn iter(*self) -> u64 = 0u64
}

extend Buf {
    /// Back in the default group: a heading ends with its block.
    pub fn first(*self) -> u64 = 0u64

    /// # Create
    pub fn with_len(len: u64) -> Buf = Buf { len }
}

extend Buf: Clone {
    fn clone(*self) -> Buf = Buf { len: self.len }
}

pub struct Plain {}

pub fn free() {}
"#,
    )
    .unwrap();
    let module = extract_module(&SourceFile {
        title: "sample/buf".to_string(),
        file: path,
        package: Some("sample".to_string()),
    })
    .unwrap();
    let buf = &module.items[0];
    let groups: Vec<(Option<&str>, Vec<&str>)> = buf
        .groups
        .iter()
        .map(|g| {
            (
                g.name.as_deref(),
                g.methods.iter().map(|m| m.name.as_str()).collect(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            (None, vec!["raw", "first"]),
            (Some("Create"), vec!["new", "with_len"]),
            (Some("Size"), vec!["len", "is_empty"]),
            (Some("Iter"), vec!["iter"]),
        ]
    );
    // the heading's own block describes the group; the rest of a method's
    // block after its heading is the method's docs
    assert_eq!(buf.groups[2].docs.as_deref(), Some("How full the buffer is."));
    assert_eq!(buf.groups[1].methods[0].docs.as_deref(), Some("An empty Buf."));
    assert!(buf.groups[2].methods[0].docs.as_deref().unwrap().contains("# Examples"));

    let docs = Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: Some("sample".to_string()),
        modules: vec![module],
    };
    let out = temp.path().join("site");
    render_html(&docs, &out).unwrap();
    let html = std::fs::read_to_string(out.join("sample/buf.html")).unwrap();
    // Contents: the type, its groups, its trait impls; other types; functions
    assert!(html.contains(concat!(
        "<li><a href=\"#Buf\">struct Buf</a>\n <ul>",
        "<li><a href=\"#Buf.methods\">Methods</a> · <a href=\"#Buf.create\">Create</a>",
        " · <a href=\"#Buf.size\">Size</a> · <a href=\"#Buf.iter-group\">Iter</a></li>",
        "<li><a href=\"#Buf.traits\">Trait impls</a>: <a href=\"#Buf.Clone\">Clone</a></li></ul></li>\n",
        "<li><a href=\"#other-types\">Other types</a>: <a href=\"#Plain\">Plain</a></li>\n",
        "<li><a href=\"#functions\">Functions</a></li>\n",
    )));
    assert!(html.contains("<h3 id=\"Buf.size\">Size</h3>\n<p>How full the buffer is.</p>"));
    assert!(html.contains("<h3 id=\"Buf.iter-group\">Iter</h3>"));
    assert!(html.contains("<dt id=\"Buf.iter\">"));
    // the Examples heading stays in the method's docs, below the group heading
    assert!(html.contains("<h4>Examples</h4>"));
    assert!(!html.contains("Internal"));

    let md = temp.path().join("md");
    render_markdown(&docs, &md).unwrap();
    let markdown = std::fs::read_to_string(md.join("sample/buf.md")).unwrap();
    assert!(markdown.contains("### Size\n\nHow full the buffer is.\n\n#### `len`"));
}

/// A package `audio` with `lib`, `voice`, `fx/reverb` and `fx/util`, whose
/// docs link every way a link can.
fn linked_package(temp: &std::path::Path) -> std::path::PathBuf {
    let package_dir = temp.join("package");
    let src = package_dir.join("src");
    std::fs::create_dir_all(src.join("fx")).unwrap();
    std::fs::write(package_dir.join("vestry.toml"), "[project]\nname = \"audio\"\n").unwrap();
    std::fs::write(
        src.join("lib.hv"),
        "//! Start at [`voice`], or [`Voice::play`] through the re-export.\npub import voice { Voice }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("voice.hv"),
        "//! Voices. See [`self/fx/reverb`] and [`fx/reverb::wet`].\n\
         import fx/util { Gain }\n\
         import fx/reverb\n\
         /// Played through a [`Gain`], see [`Gain::clone`] and [`reverb`].\n\
         pub struct Voice {}\n\
         extend Voice {\n\
         \x20   /// Like [`stop`](https://example.com) but [`Voice::stop()`], and [`missing`].\n\
         \x20   pub fn play(*self) {}\n\
         \x20   pub fn stop(*self) {}\n\
         }\n",
    )
    .unwrap();
    std::fs::write(src.join("fx/reverb.hv"), "pub fn wet() {}\n").unwrap();
    std::fs::write(
        src.join("fx/util.hv"),
        "pub struct Gain {}\nextend Gain: Clone {\n    fn clone(*self) -> Gain = Gain {}\n}\n",
    )
    .unwrap();
    package_dir
}

fn documentation_of(inputs: &[std::path::PathBuf]) -> Documentation {
    let sources = collect_hv_files(inputs);
    let mut modules: Vec<ModuleDoc> = sources
        .iter()
        .map(|source| extract_module(source).unwrap())
        .collect();
    modules.sort_by(|a, b| a.title.cmp(&b.title));
    Documentation {
        dependencies: Vec::new(),
        dependency_modules: Vec::new(),
        package: sources[0].package.clone(),
        modules,
    }
}

#[test]
fn intra_doc_links_resolve_like_imports() {
    let temp = tempfile::tempdir().unwrap();
    let docs = documentation_of(&[linked_package(temp.path())]);
    let out = temp.path().join("site");
    let warnings = render_html(&docs, &out).unwrap();
    assert_eq!(
        warnings,
        vec!["unresolved link `[`missing`]` in the docs of audio/voice".to_string()]
    );

    let root = std::fs::read_to_string(out.join("index.html")).unwrap();
    // a module path, and an item followed through a `pub import`
    assert!(root.contains("<a href=\"audio/voice.html\"><code>voice</code></a>"));
    assert!(root.contains("<a href=\"audio/voice.html#Voice.play\"><code>Voice::play</code></a>"));

    let voice = std::fs::read_to_string(out.join("audio/voice.html")).unwrap();
    // `self/` paths, paths relative to the module's directory, and an item in one
    assert!(voice.contains("<a href=\"../audio/fx/reverb.html\"><code>self/fx/reverb</code></a>"));
    assert!(voice.contains("<a href=\"../audio/fx/reverb.html#wet\"><code>fx/reverb::wet</code></a>"));
    // names a plain `import` brings in, a trait impl's method, a module by
    // the name a whole-module import gives it
    assert!(voice.contains("<a href=\"../audio/fx/util.html#Gain\"><code>Gain</code></a>"));
    assert!(voice.contains("<a href=\"../audio/fx/util.html#Gain\"><code>Gain::clone</code></a>"));
    assert!(voice.contains("<a href=\"../audio/fx/reverb.html\"><code>reverb</code></a>"));
    // same page: just the fragment; `()` allowed; ordinary links untouched
    assert!(voice.contains("<a href=\"#Voice.stop\"><code>Voice::stop()</code></a>"));
    assert!(voice.contains("<a href=\"https://example.com\"><code>stop</code></a>"));
    // an unresolved link stays text
    assert!(voice.contains("[<code>missing</code>]"));
    // the module summary on the parent page resolves from its own module
    assert!(root.contains("Voices."));

    let md = temp.path().join("md");
    let warnings = render_markdown(&docs, &md).unwrap();
    assert_eq!(warnings.len(), 1);
    let voice_md = std::fs::read_to_string(md.join("audio/voice.md")).unwrap();
    assert!(voice_md.contains("[`self/fx/reverb`](../audio/fx/reverb.md)"));
    assert!(voice_md.contains("[`fx/reverb::wet`](../audio/fx/reverb.md#wet)"));
    assert!(voice_md.contains("[`Voice::stop()`](#voice)"));
    assert!(voice_md.contains("[`stop`](https://example.com)"));
    assert!(voice_md.contains("and [`missing`]."));
    let root_md = std::fs::read_to_string(md.join("audio/index.md")).unwrap();
    assert!(root_md.contains("[`voice`](../audio/voice.md)"));
}

#[test]
fn intra_doc_links_reach_other_documented_packages() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("base");
    std::fs::create_dir_all(base.join("src")).unwrap();
    std::fs::write(base.join("vestry.toml"), "[project]\nname = \"base\"\n").unwrap();
    std::fs::write(base.join("src/lib.hv"), "pub fn helper() {}\n").unwrap();
    std::fs::write(base.join("src/mem.hv"), "pub fn copy() {}\n").unwrap();
    let app = temp.path().join("app");
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::write(app.join("vestry.toml"), "[project]\nname = \"app\"\n").unwrap();
    std::fs::write(
        app.join("src/lib.hv"),
        "/// Uses [`base/mem::copy`] and [`base/mem`].\npub fn run() {}\n",
    )
    .unwrap();
    let both = documentation_of(&[base.clone(), app.clone()]);
    let warnings = render_html(&both, &temp.path().join("both")).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let page = std::fs::read_to_string(temp.path().join("both/app.html")).unwrap();
    assert!(page.contains("<a href=\"base/mem.html#copy\"><code>base/mem::copy</code></a>"));

    // documented alone, the other package is out of reach
    let alone = documentation_of(&[app]);
    let warnings = render_html(&alone, &temp.path().join("alone")).unwrap();
    assert_eq!(warnings.len(), 2);
}

#[test]
fn deny_warnings_fails_after_writing() {
    let temp = tempfile::tempdir().unwrap();
    let package = linked_package(temp.path());
    let args = |deny_warnings| crate::DocArgs {
        inputs: vec![package.clone()],
        out: temp.path().join("site"),
        format: crate::OutputFormat::Html,
        no_deps: false,
        deny_warnings,
    };
    assert_eq!(generate(&args(false)), Ok(()));
    std::fs::remove_dir_all(temp.path().join("site")).unwrap();
    assert_eq!(generate(&args(true)), Err(()));
    assert!(temp.path().join("site/audio/voice.html").exists());
}

#[test]
fn path_dependencies_resolve_but_get_no_pages() {
    let temp = tempfile::tempdir().unwrap();
    let package = |name: &str, deps: &str, lib: &str| {
        let dir = temp.path().join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("vestry.toml"),
            format!("[project]\nname = \"{name}\"\n\n[dependencies]\n{deps}"),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.hv"), lib).unwrap();
        dir
    };
    package("low", "", "//! The bottom. Of it all.\npub fn floor() {}\n");
    package("base", "low = { path = \"../low\" }\n", "//! Basics.\npub fn copy() {}\n");
    let app = package(
        "app",
        "base = { path = \"../base\" }\nremote = { git = \"https://example.com/r\" }\n",
        "//! Uses [`base::copy`] and [`low`].\npub import base { copy }\n",
    );
    let args = |inputs: Vec<std::path::PathBuf>, no_deps| crate::DocArgs {
        inputs,
        out: temp.path().join("site"),
        format: crate::OutputFormat::Html,
        no_deps,
        deny_warnings: true,
    };

    // dependencies, transitive ones too, are loaded so links resolve (no
    // warning), but get no pages: a link into one is plain text
    assert_eq!(generate(&args(vec![app.clone()], false)), Ok(()));
    let site = temp.path().join("site");
    let root = std::fs::read_to_string(site.join("index.html")).unwrap();
    assert!(root.contains("<h1>Package <code>app</code></h1>"));
    assert!(root.contains("and <code>low</code>."));
    // `pub import base { copy }` copies `copy` here, so links stay on this page
    assert!(root.contains("<a href=\"#copy\"><code>base::copy</code></a>"));
    assert!(root.contains(
        "<dt id=\"copy\"><a class=\"self\" href=\"#copy\"><span class=\"k\">fn</span> <b>copy</b>()</a> <small>from <code>base</code></small></dt>"
    ));
    assert!(!root.contains("id=\"reexports\""));
    assert!(!root.contains("id=\"dependencies\""));
    assert!(!site.join("base.html").exists());
    assert!(!site.join("low.html").exists());

    // `--no-deps`: only the input, and its links into dependencies fail
    std::fs::remove_dir_all(&site).unwrap();
    assert_eq!(generate(&args(vec![app.clone()], true)), Err(()));
    assert!(site.join("index.html").exists());
    assert!(!site.join("base.html").exists());

    // a dependency that is also an input is documented, once
    std::fs::remove_dir_all(&site).unwrap();
    let base = temp.path().join("base");
    assert_eq!(generate(&args(vec![app, base], false)), Ok(()));
    assert!(site.join("base.html").exists());
    let search = std::fs::read_to_string(site.join("search-index.js")).unwrap();
    assert_eq!(search.matches("[\"base::copy\"").count(), 1);
}

/// `app` depends on `low`: `app/num` mirrors `low/num`, and `app` re-exports
/// all of `low/opt`.
fn package_with_dependency(temp: &std::path::Path) -> std::path::PathBuf {
    let write = |path: &str, text: &str| {
        let path = temp.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("low/vestry.toml", "[project]\nname = \"low\"\n");
    write(
        "low/src/lib.hv",
        "//! Low.\n/// The floor. See [`top`].\npub fn floor() {}\npub fn top() {}\n",
    );
    write(
        "low/src/num.hv",
        "extend u32 {\n    /// Half; see [`u32::twice`].\n    pub fn half(self) -> u32 = self / 2\n    pub fn twice(self) -> u32 = self * 2\n}\nextend u32: Clone {\n    fn clone(*self) -> u32 = *self\n}\n",
    );
    write(
        "low/src/opt.hv",
        "//! Maybe values. Use [`Maybe::get`].\npub enum Maybe<T> { No, Yes(T) }\nextend Maybe<T> {\n    pub fn get(self) -> T = abort()\n}\n",
    );
    write(
        "app/vestry.toml",
        "[project]\nname = \"app\"\n\n[dependencies]\nlow = { path = \"../low\" }\n",
    );
    write(
        "app/src/lib.hv",
        "//! App. See [`opt`], [`Maybe`] and [`floor`].\npub import low/opt\npub import low/opt { Maybe }\npub import low { floor }\n",
    );
    write(
        "app/src/num.hv",
        "//! Numbers.\nextend u32: Show {\n    fn show(*self) -> i32 = 0\n}\n",
    );
    temp.join("app")
}

#[test]
fn dependency_extensions_merge_into_mirrored_modules() {
    let temp = tempfile::tempdir().unwrap();
    let app = package_with_dependency(temp.path());
    let site = temp.path().join("site");
    let args = crate::DocArgs {
        inputs: vec![app],
        out: site.clone(),
        format: crate::OutputFormat::Html,
        no_deps: false,
        deny_warnings: true,
    };
    assert_eq!(generate(&args), Ok(()));

    let num = std::fs::read_to_string(site.join("app/num.html")).unwrap();
    // the dependency's methods, marked, then its impls before this module's
    assert!(num.contains(
        "<h3 id=\"u32.methods\">Methods <small>from <code>low/num</code></small></h3>"
    ));
    assert!(num.contains("<dt id=\"u32.half\">"));
    let clone = num.find("<dt id=\"u32.Clone\">").unwrap();
    let show = num.find("<dt id=\"u32.Show\">").unwrap();
    assert!(clone < show);
    assert!(num[clone..show].contains("<small>from <code>low/num</code></small>"));
    assert!(!num[show..].contains("<small>from"));
    // a link in the copied docs goes to the merged copy on this page
    assert!(num.contains("<a href=\"#u32.twice\"><code>u32::twice</code></a>"));

    // the dependency gets no page of its own
    assert!(!site.join("low/num.html").exists());
}

#[test]
fn whole_module_reexports_get_a_copy_in_the_package() {
    let temp = tempfile::tempdir().unwrap();
    let app = package_with_dependency(temp.path());
    let site = temp.path().join("site");
    let args = |no_deps| crate::DocArgs {
        inputs: vec![app.clone()],
        out: site.clone(),
        format: crate::OutputFormat::Html,
        no_deps,
        deny_warnings: !no_deps,
    };
    assert_eq!(generate(&args(false)), Ok(()));

    let opt = std::fs::read_to_string(site.join("app/opt.html")).unwrap();
    assert!(opt.contains("<h1>Module <code>app/opt</code></h1>"));
    assert!(opt.contains("Re-exported from <code>low/opt</code>."));
    assert!(opt.contains("<span><a href=\"../index.html\">app</a> / opt</span>"));
    assert!(opt.contains("<a href=\"#Maybe.get\"><code>Maybe::get</code></a>"));

    let root = std::fs::read_to_string(site.join("index.html")).unwrap();
    // listed as a module, not a re-export; links go to the copy
    let modules = &root[root.find("id=\"modules\"").unwrap()..root.find("id=\"reexports\"").unwrap()];
    assert!(modules.contains("<a href=\"app/opt.html\">opt</a></td><td>Maybe values.</td>"));
    let reexports = &root[root.find("id=\"reexports\"").unwrap()..];
    assert!(!reexports.contains("module low/opt"));
    assert!(reexports.contains("<a href=\"app/opt.html#Maybe\">Maybe</a>"));
    assert!(root.contains("<a href=\"app/opt.html\"><code>opt</code></a>"));
    assert!(root.contains("<a href=\"app/opt.html#Maybe\"><code>Maybe</code></a>"));
    let search = std::fs::read_to_string(site.join("search-index.js")).unwrap();
    assert!(search.contains("[\"app/opt::Maybe\""));
    // a name re-exported on its own is copied onto the page instead, and a
    // link in its docs still reaches its dependency neighbour
    assert!(!reexports[..reexports.find("</table>").unwrap()].contains("floor"));
    assert!(root.contains("<a href=\"#floor\"><code>floor</code></a>"));
    assert!(root.contains("<b>floor</b>()</a> <small>from <code>low</code></small></dt>"));
    // `top` is not re-exported, so the link resolves but has no page here
    assert!(root.contains("See <code>top</code>."));
    assert!(search.contains("[\"app::floor\""));

    // the dependency gets no page of its own
    assert!(!site.join("low/opt.html").exists());

    // without dependencies there is nothing to copy
    std::fs::remove_dir_all(&site).unwrap();
    assert_eq!(generate(&args(true)), Ok(()));
    assert!(!site.join("app/opt.html").exists());
    let root = std::fs::read_to_string(site.join("index.html")).unwrap();
    assert!(root.contains("module low/opt"));

    // markdown: the same copy and markers
    let md = temp.path().join("md");
    let mut markdown_args = args(false);
    markdown_args.out = md.clone();
    markdown_args.format = crate::OutputFormat::Markdown;
    assert_eq!(generate(&markdown_args), Ok(()));
    let opt_md = std::fs::read_to_string(md.join("app/opt.md")).unwrap();
    assert!(opt_md.contains("_Re-exported from `low/opt`._"));
    let root_md = std::fs::read_to_string(md.join("app/index.md")).unwrap();
    assert!(root_md.contains("## `floor`\n\n_From `low`._"));
    let num_md = std::fs::read_to_string(md.join("app/num.md")).unwrap();
    assert!(num_md.contains("_From `low/num`._"));
}

#[test]
fn a_folder_lib_documents_the_folder() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("package");
    let write = |path: &str, text: &str| {
        let path = package.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("vestry.toml", "[project]\nname = \"audio\"\n");
    write("src/lib.hv", "//! Audio. See [`self/fx`].\n");
    write("src/fx/lib.hv", "//! Effects. All of them.\n");
    write("src/fx/reverb.hv", "//! Rooms. Back to [`self/fx`].\npub fn wet() {}\n");
    let sources = collect_hv_files(std::slice::from_ref(&package));
    let titles: Vec<&str> = sources.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["audio/fx", "audio/fx/reverb", "audio"]);

    let docs = documentation_of(std::slice::from_ref(&package));
    assert!(docs.modules.iter().find(|m| m.title == "audio/fx").unwrap().folder);
    let out = temp.path().join("site");
    assert!(render_html(&docs, &out).unwrap().is_empty());
    let fx = std::fs::read_to_string(out.join("audio/fx/index.html")).unwrap();
    assert!(fx.contains("<h1>Directory <code>audio/fx/</code></h1>\n<p>Effects. All of them.</p>"));
    assert!(fx.contains("<span><a href=\"../../index.html\">audio</a> / fx/</span>"));
    assert!(fx.contains(">reverb</a></td><td>Rooms.</td>"));
    assert!(!fx.contains(">lib</a>"));
    assert!(!out.join("audio/fx.html").exists());
    let root = std::fs::read_to_string(out.join("index.html")).unwrap();
    assert!(root.contains("<a href=\"audio/fx/index.html\">fx/</a></td><td>Effects.</td>"));
    assert!(root.contains("<a href=\"audio/fx/index.html\"><code>self/fx</code></a>"));
    let reverb = std::fs::read_to_string(out.join("audio/fx/reverb.html")).unwrap();
    assert!(reverb.contains("<a href=\"../../audio/fx/index.html\"><code>self/fx</code></a>"));
    assert!(reverb.contains("<a href=\"../../index.html\">audio</a> / <a href=\"../../audio/fx/index.html\">fx</a> / reverb"));

    let md = temp.path().join("md");
    render_markdown(&docs, &md).unwrap();
    let fx_md = std::fs::read_to_string(md.join("audio/fx/index.md")).unwrap();
    assert!(fx_md.contains("Effects. All of them."));
    let audio_index = std::fs::read_to_string(md.join("audio/index.md")).unwrap();
    assert!(audio_index.contains("[`self/fx`](fx/index.md)") || audio_index.contains("(../audio/fx/index.md)"));

    // a folder can have its docs in one place only
    write("src/fx.hv", "//! Also effects.\n");
    let sources = collect_hv_files(&[package]);
    assert_eq!(sources.iter().filter(|s| s.title == "audio/fx").count(), 1);
}

/// A dependency's whole-module re-export is reachable by the path it gives
/// the module (`std/cmp` for `pub import core/cmp`), and a member merged in
/// from a mirrored module (`std/numeric/f32::f32::total_cmp`, declared by
/// core's) is too, though neither has a page here.
#[test]
fn links_through_a_dependency_reexport_resolve() {
    let temp = tempfile::tempdir().unwrap();
    let write = |path: &str, text: &str| {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("low/vestry.toml", "[project]\nname = \"low\"\n");
    write("low/src/lib.hv", "//! Low.\n");
    write("low/src/cmp.hv", "pub trait Eq {}\n");
    write("low/src/num.hv", "extend u32 {\n    pub fn half(self) -> u32 = self / 2\n}\n");
    write(
        "mid/vestry.toml",
        "[project]\nname = \"mid\"\n\n[dependencies]\nlow = { path = \"../low\" }\n",
    );
    write("mid/src/lib.hv", "//! Mid.\npub import low/cmp\n");
    write("mid/src/num.hv", "extend u32 {\n    pub fn twice(self) -> u32 = self * 2\n}\n");
    write(
        "app/vestry.toml",
        "[project]\nname = \"app\"\n\n[dependencies]\nmid = { path = \"../mid\" }\n",
    );
    write(
        "app/src/lib.hv",
        "//! See [`mid/cmp::Eq`] and [`mid/num::u32::half`].\npub fn run() {}\n",
    );
    let site = temp.path().join("site");
    let args = crate::DocArgs {
        inputs: vec![temp.path().join("app")],
        out: site.clone(),
        format: crate::OutputFormat::Html,
        no_deps: false,
        deny_warnings: true,
    };
    assert_eq!(generate(&args), Ok(()));
    let root = std::fs::read_to_string(site.join("index.html")).unwrap();
    assert!(root.contains("See <code>mid/cmp::Eq</code> and <code>mid/num::u32::half</code>."));
    assert!(!site.join("mid.html").exists());
}
