#![expect(clippy::panic, reason = "a test helper fails the test that calls it")]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{fs, iter};

use syn::{
    Attribute, Expr, Fields, FieldsNamed, GenericArgument, GenericParam, Generics, Ident, ImplItem,
    Item, ItemEnum, Lit, LitStr, PathArguments, Type, UseTree,
};

#[test]
fn configuration_keys() {
    let table = Sources::read(&[
        "src/libs/aws/src",
        "src/app/carrier/src",
        "src/app/config/src",
        "src/app/containerd/src",
        "src/app/engine/src",
        "src/app/route/src",
        "src/app/runtime/src",
        "src/app/schema/src",
        "src/providers/ec2/src",
        "src/providers/modal/src",
    ])
    .table("config::Tables", Direction::In);
    guide::assert_snapshot("docs/configuration.md", "configuration-keys", &table);
}

#[test]
fn workflow_keys() {
    let table = Sources::read(&["src/app/schema/src"]).table("schema::ir::Workflow", Direction::In);
    guide::assert_snapshot("docs/workflows.md", "workflow-keys", &table);
}

#[test]
fn op_replies() {
    let table = Sources::read(&["src/app/schema/src"])
        .table("schema::sandbox::op::OpReply", Direction::Out);
    guide::assert_snapshot("docs/workflows.md", "op-replies", &table);
}

#[test]
fn exit_statuses() {
    let sources = Sources::read(&["src/app/voice/src"]);
    let found = sources.find(ROOT, &syn::parse_str("voice::Exit").unwrap());
    let Some(
        place @ Place {
            def: Def::Enum(item),
            ..
        },
    ) = found
    else {
        panic!("`voice::Exit` is no enum");
    };
    let mut table = String::from("| Status | Meaning |\n| --- | --- |\n");
    for variant in &item.variants {
        let Some((_, Expr::Lit(code))) = &variant.discriminant else {
            panic!("`{}` names no status", variant.ident);
        };
        let Lit::Int(code) = &code.lit else {
            panic!("`{}` names no status", variant.ident);
        };
        let meaning = sources.documented(place.scope(), &variant.attrs, &variant.ident);
        writeln!(table, "| {code} | {} |", meaning.replace('|', "\\|")).unwrap();
    }
    guide::assert_snapshot("docs/running.md", "exit-statuses", &table);
}

#[test]
fn policy_principals() {
    use aws_host::Principal;

    let mut table = String::from("| Principal | Who needs the policy |\n| --- | --- |\n");
    for principal in Principal::ALL {
        let who = match principal {
            Principal::Controller => "The controller and the providers its jobs use.",
            Principal::Timer => "The EC2 timer that terminates sandbox instances.",
            Principal::Sandbox => "EC2 sandbox instances that pull their images.",
            Principal::ModalPull => "The role Modal assumes to import sandbox images.",
            Principal::Client => "A machine configured with `[controllers.<name>.aws]`.",
            Principal::Check => "`pumpkin-admin check` when it reads the deployment.",
        };
        writeln!(table, "| `{}` | {who} |", principal.name()).unwrap();
    }
    guide::assert_snapshot("docs/controller.md", "policy-principals", &table);
}

#[test]
fn policy_placeholders() {
    let sources = Sources::read(&[
        "src/libs/aws/src",
        "src/hosts/aws/src",
        "src/providers/ec2/src",
    ]);
    let policies = (aws_host::Principal::ALL.iter())
        .map(|principal| (principal.name(), aws_host::policy(*principal)));
    let mut taken: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (principal, policy) in policies {
        for written in policy.split("${").skip(1) {
            let written = format!("${{{}}}", &written[..written.find('}').unwrap()]);
            let principals = taken.entry(written).or_default();
            if !principals.contains(&principal) {
                principals.push(principal);
            }
        }
    }
    let mut table = String::from("| Placeholder | Policies | Meaning |\n| --- | --- | --- |\n");
    for (written, principals) in taken {
        let found =
            (sources.consts.iter()).find(|it| placeholder(&it.expr).as_deref() == Some(&written));
        let Some(found) = found else {
            panic!("`{written}` is in a policy, but no `Placeholder` or `List` names it");
        };
        let scope = Scope {
            krate: &found.krate,
            module: &found.module,
            owner: None,
        };
        let meaning = sources.doc(scope, &found.attrs);
        assert!(
            !meaning.is_empty(),
            "the placeholder `{written}` says nothing in a doc"
        );
        let principals: Vec<String> = principals.iter().map(|it| format!("`{it}`")).collect();
        let meaning = meaning.replace('|', "\\|");
        writeln!(
            table,
            "| `{written}` | {} | {meaning} |",
            principals.join(", ")
        )
        .unwrap();
    }
    guide::assert_snapshot("docs/controller.md", "policy-placeholders", &table);
}

/// Each default that serde declares, by the function that gives it, as the table shows its value.
fn defaults() -> BTreeMap<&'static str, String> {
    let socket = config::default_containerd_socket();
    let read_idle = route::ReadIdle::default().0.get();
    BTreeMap::from([
        ("bool::default", format!("`{}`", bool::default())),
        (
            "config::default_containerd_namespace",
            format!("`{}`", config::default_containerd_namespace()),
        ),
        (
            "config::default_containerd_socket",
            format!("`{}`", socket.display()),
        ),
        (
            "ec2::default_startup_seconds",
            duration(ec2::default_startup_seconds().get().into()),
        ),
        ("route::ReadIdle::default", duration(read_idle.into())),
        (
            "config::Upstreams::default",
            none(
                serde_json::to_value(config::Upstreams::default()).unwrap()
                    == serde_json::json!({}),
            ),
        ),
        (
            "schema::Egress::default",
            none(schema::ir::Egress::default().is_empty()),
        ),
        (
            "schema::Env::default",
            none(schema::ir::Env::default().as_slice().is_empty()),
        ),
    ])
}

/// Each constant that a doc names, by its path, as the build gives it.
fn constants() -> BTreeMap<&'static str, Evaluated> {
    use Evaluated::{Float, Number, Text};
    use schema::{ir, sandbox, workflow};
    let size = |bytes: usize| Number(u128::try_from(bytes).unwrap());
    let long = |number: u64| Number(number.into());
    let named = config::controller::MAX_CONTROLLER_NAME_BYTES;
    BTreeMap::from([
        ("config::controller::MAX_CONTROLLER_NAME_BYTES", size(named)),
        (
            "runtime::price::MAX_USD_PER_MTOK",
            Float(runtime::MAX_USD_PER_MTOK),
        ),
        (
            "schema::ir::asset::MAX_ASSET_FILES",
            size(ir::MAX_ASSET_FILES),
        ),
        (
            "schema::ir::container::MAX_LABEL_BYTES",
            size(ir::MAX_LABEL_BYTES),
        ),
        (
            "schema::ir::values::MAX_HEADER_NAME_BYTES",
            size(ir::MAX_HEADER_NAME_BYTES),
        ),
        (
            "schema::ir::values::MAX_NAME_BYTES",
            size(ir::MAX_NAME_BYTES),
        ),
        ("schema::ir::values::MAX_URL_BYTES", size(ir::MAX_URL_BYTES)),
        (
            "schema::ir::values::MAX_WORKFLOW_NAME_BYTES",
            size(ir::MAX_WORKFLOW_NAME_BYTES),
        ),
        (
            "schema::ir::values::SHA256_HEX_DIGITS",
            size(ir::SHA256_HEX_DIGITS),
        ),
        (
            "schema::sandbox::MAX_OP_PAYLOAD_BYTES",
            long(sandbox::MAX_OP_PAYLOAD_BYTES),
        ),
        (
            "schema::sandbox::MAX_TRANSFER_BYTES",
            long(sandbox::MAX_TRANSFER_BYTES),
        ),
        (
            "schema::sandbox::SANDBOXCTL_PATH",
            Text(sandbox::SANDBOXCTL_PATH.into()),
        ),
        (
            "schema::sandbox::op::OUTPUT_TAIL_BYTES",
            size(sandbox::op::OUTPUT_TAIL_BYTES),
        ),
        (
            "schema::sandbox::op::REASON_BYTES",
            size(sandbox::op::REASON_BYTES),
        ),
        (
            "schema::workflow::MAX_RUN_SECONDS",
            long(workflow::MAX_RUN_SECONDS),
        ),
        (
            "schema::workflow::MAX_STARTUP_SECONDS",
            long(workflow::MAX_STARTUP_SECONDS),
        ),
        (
            "schema::workflow::MAX_USD_PER_HOUR",
            Float(workflow::MAX_USD_PER_HOUR),
        ),
    ])
}

/// What a default that is empty shows as.
fn none(empty: bool) -> String {
    assert!(empty, "a default shown as none holds something");
    "none".to_owned()
}

fn placeholder(expr: &Expr) -> Option<String> {
    let Expr::Call(call) = expr else {
        return None;
    };
    let Expr::Path(callee) = &*call.func else {
        return None;
    };
    let (Some(Expr::Lit(name)), [ty, new]) = (call.args.first(), &segments(&callee.path)[..])
    else {
        return None;
    };
    let Lit::Str(name) = &name.lit else {
        return None;
    };
    match (ty.as_str(), new.as_str()) {
        ("Placeholder", "new") => Some(format!("${{{}}}", name.value())),
        ("List", "new") => Some(format!("${{jsonencode({})}}", name.value())),
        _ => None,
    }
}

const LEAVES: &[&str] = &[
    "Ipv4Addr",
    "Map",
    "NonZeroU32",
    "NonZeroU64",
    "PathBuf",
    "SocketAddr",
    "String",
    "Value",
    "bool",
    "f64",
    "i32",
    "i64",
    "u16",
    "u32",
    "u64",
];

/// The code's own types that a key holds whole, as its doc says them.
const OPAQUE: &[&str] = &["Body", "FinalBody"];

const EMPTY: &[&str] = &["BTreeMap", "BTreeSet", "Map", "PathBuf", "String", "Vec"];

const ROOT: Scope<'static> = Scope {
    krate: "",
    module: &[],
    owner: None,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    In,
    Out,
}

type Module = (String, Vec<String>);

#[derive(Default)]
struct Sources {
    crates: BTreeSet<String>,
    modules: BTreeSet<Module>,
    places: Vec<Place>,
    consts: Vec<Const>,
    keyed: Vec<Keyed>,
    fns: Vec<(Module, String, Vec<Attribute>)>,
    uses: BTreeMap<(Module, String), (Vec<String>, bool)>,
    configured: BTreeSet<Module>,
    globs: BTreeMap<Module, Vec<Vec<String>>>,
    by_hand: Vec<(Module, Vec<String>, &'static str)>,
}

struct Place {
    krate: String,
    module: Vec<String>,
    def: Def,
}

fn configures(attributes: &[Attribute]) -> bool {
    (attributes.iter())
        .any(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
}

/// Fails the test where `attributes` name a `cfg` or a `cfg_attr`, by which a build may read the
/// item, field or variant at `what` as other than its source says.
fn plain(attributes: &[Attribute], what: &str) {
    assert!(
        !configures(attributes),
        "`{what}` has a `cfg` or `cfg_attr`, which the table can't follow: write it for every \
         build"
    );
}

enum Def {
    Struct(syn::ItemStruct),
    Enum(ItemEnum),
    Checked(Ident, Vec<Attribute>),
}

fn declared_keys(tokens: proc_macro2::TokenStream) -> (Ident, BTreeMap<String, bool>) {
    let declared = |input: syn::parse::ParseStream<'_>| {
        let owner: Ident = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        input.parse::<Ident>()?;
        let body;
        syn::braced!(body in input);
        let mut keys = BTreeMap::new();
        while !body.is_empty() {
            body.parse::<Ident>()?;
            body.parse::<syn::Token![:]>()?;
            let key: LitStr = body.parse()?;
            body.parse::<syn::Token![,]>()?;
            let optional: syn::LitBool = body.parse()?;
            body.parse::<syn::Token![;]>()?;
            keys.insert(key.value(), optional.value);
        }
        Ok((owner, keys))
    };
    syn::parse::Parser::parse2(declared, tokens).unwrap()
}

struct Keyed {
    krate: String,
    module: Vec<String>,
    owner: String,
    keys: BTreeMap<String, bool>,
}

struct Const {
    krate: String,
    module: Vec<String>,
    owner: Option<String>,
    name: String,
    attrs: Vec<Attribute>,
    expr: Expr,
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    krate: &'a str,
    module: &'a [String],
    owner: Option<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Blank,
    Yes,
    Null,
}

struct Row {
    key: String,
    mark: Mark,
    meaning: String,
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a serde attribute, given or not"
)]
struct Serde {
    rename: Option<String>,
    rename_all: Option<String>,
    try_from: Option<String>,
    into: Option<String>,
    tag: Option<String>,
    untagged: bool,
    transparent: bool,
    default: bool,
    default_from: Option<String>,
    decoded_by: Option<String>,
    flatten: bool,
    skipped_if: bool,
}

impl Def {
    fn name(&self) -> String {
        match self {
            Self::Struct(item) => item.ident.to_string(),
            Self::Enum(item) => item.ident.to_string(),
            Self::Checked(ident, _) => ident.to_string(),
        }
    }

    fn attributes(&self) -> &[Attribute] {
        match self {
            Self::Struct(item) => &item.attrs,
            Self::Enum(item) => &item.attrs,
            Self::Checked(_, attrs) => attrs,
        }
    }
}

impl Place {
    fn scope(&self) -> Scope<'_> {
        Scope {
            krate: &self.krate,
            module: &self.module,
            owner: None,
        }
    }
}

impl Sources {
    fn read(paths: &[&str]) -> Self {
        let mut sources = Self::default();
        for path in paths {
            let (dir, _) = path.rsplit_once("/src").unwrap();
            let manifest = fs::read_to_string(root().join(dir).join("Cargo.toml")).unwrap();
            let name = manifest
                .lines()
                .find_map(|line| line.strip_prefix("name = "));
            let krate = name.unwrap().trim_matches('"').replace('-', "_");
            let src = root().join(dir).join("src");
            sources.crates.insert(krate.clone());
            for file in rust_files(&root().join(path)) {
                let text = fs::read_to_string(&file).unwrap();
                let syntax = syn::parse_file(&text)
                    .map_err(|error| format!("{}: {error}", file.display()))
                    .unwrap();
                let relative = file.strip_prefix(&src).unwrap().with_extension("");
                let mut module: Vec<String> = (relative.iter())
                    .map(|part| part.to_string_lossy().into_owned())
                    .collect();
                if matches!(
                    module.last().map(String::as_str),
                    Some("lib" | "main" | "mod")
                ) {
                    module.pop();
                }
                sources.modules.insert((krate.clone(), module.clone()));
                if configures(&syntax.attrs) {
                    sources.configured.insert((krate.clone(), module.clone()));
                }
                sources.items(&krate, &module, syntax.items);
            }
        }
        sources
    }

    fn items(&mut self, krate: &str, module: &[String], items: Vec<Item>) {
        let at = (krate.to_owned(), module.to_vec());
        for item in items {
            match item {
                Item::Struct(item) => {
                    self.place(krate, module, Def::Struct(item));
                }
                Item::Enum(item) => {
                    self.place(krate, module, Def::Enum(item));
                }
                Item::Macro(item) if item.mac.path.is_ident("checked_string") => {
                    let checked = |input: syn::parse::ParseStream<'_>| {
                        let attrs = input.call(Attribute::parse_outer)?;
                        let ident: Ident = input.parse()?;
                        input.parse::<proc_macro2::TokenStream>()?;
                        Ok((ident, attrs))
                    };
                    let (ident, attrs) =
                        syn::parse::Parser::parse2(checked, item.mac.tokens).unwrap();
                    self.place(krate, module, Def::Checked(ident, attrs));
                }
                Item::Macro(item) if item.mac.path.is_ident("keys") => {
                    let (owner, keys) = declared_keys(item.mac.tokens);
                    self.keyed.push(Keyed {
                        krate: krate.to_owned(),
                        module: module.to_vec(),
                        owner: owner.to_string(),
                        keys,
                    });
                }
                Item::Const(item) => self.consts.push(Const {
                    krate: krate.to_owned(),
                    module: module.to_vec(),
                    owner: None,
                    name: item.ident.to_string(),
                    attrs: item.attrs,
                    expr: *item.expr,
                }),
                Item::Use(item) => {
                    let configured = configures(&item.attrs);
                    self.uses_of(&at, &item.tree, &[], configured);
                }
                Item::Fn(item) => {
                    self.fns
                        .push((at.clone(), item.sig.ident.to_string(), item.attrs));
                }
                Item::Impl(item) => self.implemented(&at, item),
                Item::Mod(item) => {
                    let mut inner = module.to_vec();
                    inner.push(item.ident.to_string());
                    self.modules.insert((krate.to_owned(), inner.clone()));
                    if configures(&item.attrs) {
                        self.configured.insert((krate.to_owned(), inner.clone()));
                    }
                    if let Some((_, items)) = item.content {
                        self.items(krate, &inner, items);
                    }
                }
                _ => {}
            }
        }
    }

    fn implemented(&mut self, at: &Module, item: syn::ItemImpl) {
        let Type::Path(ty) = &*item.self_ty else {
            return;
        };
        let path = segments(&ty.path);
        for inner in item.items {
            if let ImplItem::Const(inner) = inner {
                self.consts.push(Const {
                    krate: at.0.clone(),
                    module: at.1.clone(),
                    owner: Some(path.last().unwrap().clone()),
                    name: inner.ident.to_string(),
                    attrs: inner.attrs,
                    expr: inner.expr,
                });
            }
        }
        let serde =
            (item.trait_.as_ref()).map(|(path, _)| path.segments.last().unwrap().ident.to_string());
        match serde.as_deref() {
            Some("Deserialize") => self.by_hand.push((at.clone(), path, "Deserialize")),
            Some("Serialize") => self.by_hand.push((at.clone(), path, "Serialize")),
            Some("Default") => self.by_hand.push((at.clone(), path, "Default")),
            _ => {}
        }
    }

    fn place(&mut self, krate: &str, module: &[String], def: Def) {
        self.places.push(Place {
            krate: krate.to_owned(),
            module: module.to_vec(),
            def,
        });
    }

    fn uses_of(&mut self, at: &Module, tree: &UseTree, prefix: &[String], configured: bool) {
        let mut path = prefix.to_vec();
        match tree {
            UseTree::Path(step) => {
                path.push(step.ident.to_string());
                self.uses_of(at, &step.tree, &path, configured);
            }
            UseTree::Name(name) if name.ident == "self" => {
                let named = path.last().unwrap().clone();
                self.uses.insert((at.clone(), named), (path, configured));
            }
            UseTree::Name(name) => {
                path.push(name.ident.to_string());
                let named = name.ident.to_string();
                self.uses.insert((at.clone(), named), (path, configured));
            }
            UseTree::Rename(rename) => {
                path.push(rename.ident.to_string());
                let named = rename.rename.to_string();
                self.uses.insert((at.clone(), named), (path, configured));
            }
            UseTree::Group(group) => {
                for tree in &group.items {
                    self.uses_of(at, tree, &path, configured);
                }
            }
            UseTree::Glob(_) => self.globs.entry(at.clone()).or_default().push(path),
        }
    }

    fn absolute(&self, krate: &str, module: &[String], path: &[String]) -> Vec<String> {
        let (first, rest) = path.split_first().unwrap();
        let mut at = vec![krate.to_owned()];
        match first.as_str() {
            "crate" => {}
            "self" => at.extend(module.iter().cloned()),
            "super" => {
                let mut module = module.to_vec();
                let mut rest = path;
                while rest.first().map(String::as_str) == Some("super") {
                    module.pop();
                    rest = &rest[1..];
                }
                at.extend(module);
                at.extend(rest.iter().cloned());
                return at;
            }
            _ => {
                let child = [module, std::slice::from_ref(first)].concat();
                if !self.modules.contains(&(krate.to_owned(), child)) {
                    return path.to_vec();
                }
                at.extend(module.iter().cloned());
                at.push(first.clone());
            }
        }
        at.extend(rest.iter().cloned());
        at
    }

    fn full(&self, scope: Scope<'_>, segments: &[String]) -> Option<Vec<String>> {
        let (first, rest) = segments.split_first()?;
        let at = (scope.krate.to_owned(), scope.module.to_vec());
        if let Some((used, configured)) = self.uses.get(&(at, first.clone())) {
            assert!(
                !configured,
                "`use` of `{first}` has a `cfg`, which the table can't follow"
            );
            let mut full = self.absolute(scope.krate, scope.module, used);
            full.extend(rest.iter().cloned());
            return Some(full);
        }
        let child = [scope.module, std::slice::from_ref(first)].concat();
        if matches!(first.as_str(), "crate" | "self" | "super")
            || self.modules.contains(&(scope.krate.to_owned(), child))
        {
            return Some(self.absolute(scope.krate, scope.module, segments));
        }
        if rest.is_empty() {
            let local = [&[scope.krate.to_owned()], scope.module, segments].concat();
            return Some(local);
        }
        self.crates.contains(first).then(|| segments.to_vec())
    }

    fn resolve<'s, T, F>(&'s self, path: &[String], defined: &F) -> Option<&'s T>
    where
        F: Fn(&str, &[String], &str) -> Option<&'s T>,
    {
        let (krate, rest) = path.split_first()?;
        let (name, module) = rest.split_last()?;
        if let Some(found) = defined(krate, module, name) {
            return Some(found);
        }
        let at = (krate.clone(), module.to_vec());
        if let Some((used, configured)) = self.uses.get(&(at.clone(), name.clone())) {
            assert!(
                !configured,
                "`use` of `{name}` has a `cfg`, which the table can't follow"
            );
            let target = self.absolute(krate, module, used);
            return (target != path).then(|| self.resolve(&target, defined))?;
        }
        for glob in self.globs.get(&at).into_iter().flatten() {
            let mut target = self.absolute(krate, module, glob);
            target.push(name.clone());
            if let Some(found) = self.resolve(&target, defined) {
                return Some(found);
            }
        }
        None
    }

    fn unconfigured(&self, krate: &str, module: &[String], attributes: &[Attribute], what: &str) {
        plain(attributes, what);
        let configured = (0..=module.len()).any(|end| {
            self.configured
                .contains(&(krate.to_owned(), module[..end].to_vec()))
        });
        assert!(
            !configured,
            "`{what}` is in a module with a `cfg`, which the table can't follow"
        );
    }

    fn locate(&self, scope: Scope<'_>, segments: &[String]) -> Option<&Place> {
        let full = self.full(scope, segments)?;
        self.resolve(&full, &|krate, module, name| {
            (self.places.iter())
                .find(|it| it.krate == krate && it.module == module && it.def.name() == name)
        })
    }

    fn find(&self, scope: Scope<'_>, path: &syn::Path) -> Option<&Place> {
        let segments = segments(path);
        let name = segments.last().unwrap().as_str();
        let found = self.locate(scope, &segments);
        if LEAVES.contains(&name) || OPAQUE.contains(&name) {
            assert!(
                found.is_some() == OPAQUE.contains(&name),
                "`{}` is in `LEAVES` or `OPAQUE`, but {} the code's own: list it where it belongs",
                segments.join("::"),
                if found.is_some() { "is" } else { "isn't" }
            );
            return None;
        }
        if let Some(place) = found {
            let what = segments.join("::");
            self.unconfigured(&place.krate, &place.module, place.def.attributes(), &what);
        }
        assert!(
            found.is_some(),
            "`{}` is a type that the table neither reads nor lists as a leaf: read its crate, or \
             list it in `LEAVES`",
            segments.join("::")
        );
        found
    }

    fn constant(&self, scope: Scope<'_>, segments: &[String]) -> Option<&Const> {
        let (name, owner) = segments.split_last().unwrap();
        let owner = match owner {
            [only] if only == "Self" => Some(vec![scope.owner?.to_owned()]),
            [.., ty] if ty.starts_with(char::is_uppercase) => Some(owner.to_vec()),
            _ => None,
        };
        if let Some(owner) = owner {
            let place = self.locate(scope, &owner)?;
            return (self.consts.iter()).find(|it| {
                it.krate == place.krate
                    && it.module == place.module
                    && it.owner == Some(place.def.name())
                    && it.name == *name
            });
        }
        let full = self.full(scope, segments)?;
        self.resolve(&full, &|krate, module, name| {
            (self.consts.iter()).find(|it| {
                it.krate == krate && it.module == module && it.owner.is_none() && it.name == name
            })
        })
    }

    fn path_value(&self, scope: Scope<'_>, segments: &[String]) -> Option<Evaluated> {
        if let Some(found) = self.constant(scope, segments) {
            let owner = found.owner.iter().map(String::as_str);
            let path: Vec<&str> = (iter::once(found.krate.as_str()))
                .chain(found.module.iter().map(String::as_str))
                .chain(owner)
                .chain([found.name.as_str()])
                .collect();
            let path = path.join("::");
            self.unconfigured(&found.krate, &found.module, &found.attrs, &path);
            let Some(value) = constants().remove(path.as_str()) else {
                panic!("a doc names `{path}`, which `constants` doesn't hold");
            };
            return Some(value);
        }
        let (variant, ty) = segments.split_last()?;
        if ty.is_empty() {
            return None;
        }
        let Def::Enum(item) = &self.locate(scope, ty)?.def else {
            return None;
        };
        let container = serde(&item.attrs, Level::Container);
        assert!(
            !container.untagged,
            "a doc links `{}`, a variant of an untagged enum, which has no name of its own",
            segments.join("::")
        );
        let rule = container.rename_all;
        let variant = item.variants.iter().find(|it| it.ident == variant)?;
        let name = serde(&variant.attrs, Level::Variant).rename;
        let name = name.unwrap_or_else(|| renamed(&variant.ident.to_string(), rule.as_deref()));
        Some(Evaluated::Text(name))
    }

    fn rendered(&self, scope: Scope<'_>, doc: &str) -> String {
        assert!(
            !doc.contains("Defaults to"),
            "`{doc}` says a default in prose: declare it to serde"
        );
        let mut text = String::new();
        let mut rest = doc;
        while let Some(at) = rest.find(['[', '`']) {
            if rest[at..].starts_with('`') {
                let end = rest[at + 1..]
                    .find('`')
                    .map_or(rest.len(), |end| at + 1 + end + 1);
                text.push_str(&rest[..end]);
                rest = &rest[end..];
                continue;
            }
            text.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            let close = after
                .find(']')
                .unwrap_or_else(|| panic!("`{doc}` opens a `[`"));
            let label = &after[..close];
            let mut tail = &after[close + 1..];
            let mut target = label.trim_matches('`');
            if let Some(linked) = tail.strip_prefix('(') {
                let end = linked.find(')').unwrap();
                if linked.starts_with("http") {
                    let link = at + 1 + close + 1 + 1 + end + 1;
                    text.push_str(&rest[at..link]);
                    rest = &rest[link..];
                    continue;
                }
                target = &linked[..end];
                tail = &linked[end + 1..];
            }
            let path: Vec<String> = target.split("::").map(str::to_owned).collect();
            let value = self.path_value(scope, &path).unwrap_or_else(|| {
                panic!("`{doc}` links `{target}`, which is neither a constant nor a variant")
            });
            let (shown, after) = match value {
                Evaluated::Number(number) if let Some(after) = tail.strip_prefix(" bytes") => {
                    (bytes(number), after)
                }
                Evaluated::Number(number) if let Some(after) = tail.strip_prefix(" seconds") => {
                    (duration(number), after)
                }
                value => (value.shown(), tail),
            };
            text.push_str(&shown);
            rest = after;
        }
        text.push_str(rest);
        text
    }

    fn doc(&self, scope: Scope<'_>, attributes: &[Attribute]) -> String {
        self.rendered(scope, &doc(attributes))
    }

    fn pending(&self, doc: &Pending) -> String {
        let scope = Scope {
            krate: &doc.krate,
            module: &doc.module,
            owner: None,
        };
        self.rendered(scope, &doc.text)
    }

    fn documented(&self, scope: Scope<'_>, attributes: &[Attribute], ident: &Ident) -> String {
        let doc = self.doc(scope, attributes);
        assert!(
            !doc.is_empty(),
            "`{ident}` is a form that the table shows, but its doc says nothing"
        );
        doc
    }

    fn written(&self, place: &Place, trait_name: &str) -> Option<&Module> {
        let found = self.by_hand.iter().find(|(at, path, by)| {
            let scope = Scope {
                krate: &at.0,
                module: &at.1,
                owner: None,
            };
            *by == trait_name
                && self
                    .locate(scope, path)
                    .is_some_and(|it| std::ptr::eq(it, place))
        });
        found.map(|(at, _, _)| at)
    }

    fn decoder(&self, place: &Place, direction: Direction) -> Option<BTreeMap<String, bool>> {
        let name = place.def.name();
        let by = match direction {
            Direction::In => "Deserialize",
            Direction::Out => "Serialize",
        };
        let keys = (self.keyed.iter())
            .find(|it| it.krate == place.krate && it.module == place.module && it.owner == *name);
        let derived = matches!(place.def, Def::Checked(..)) || derives(place.def.attributes(), by);
        let keyed =
            matches!(&place.def, Def::Struct(item) if matches!(item.fields, Fields::Named(_)));
        match keys {
            Some(keys) if !derived && keyed && direction == Direction::In => {
                Some(keys.keys.clone())
            }
            _ => {
                assert!(
                    derived,
                    "`{name}` doesn't derive `{by}`, which the table reads only for a struct whose \
                     `keys!` declares its keys"
                );
                None
            }
        }
    }

    fn table(&self, root: &str, direction: Direction) -> String {
        let walk = Walk {
            sources: self,
            direction,
            defaults: defaults(),
        };
        let mut rows = Vec::new();
        walk.value(ROOT, "", &syn::parse_str(root).unwrap(), &mut rows);
        let column = match direction {
            Direction::In => "Required",
            Direction::Out => "Present",
        };
        let mut table = format!("| Key | {column} | Meaning |\n| --- | --- | --- |\n");
        for Row { key, mark, meaning } in rows {
            let mark = match mark {
                Mark::Blank => "",
                Mark::Yes => "yes",
                Mark::Null => "yes, or `null`",
            };
            let meaning = meaning.replace('|', "\\|");
            writeln!(table, "| `{key}` | {mark} | {meaning} |").unwrap();
        }
        table
    }
}

enum Evaluated {
    Number(u128),
    Float(f64),
    Text(String),
}

impl Evaluated {
    fn shown(self) -> String {
        match self {
            Self::Number(number) => number.to_string(),
            Self::Float(number) => number.to_string(),
            Self::Text(text) => format!("`{text}`"),
        }
    }
}

fn duration(seconds: u128) -> String {
    for (one, many, size) in [
        ("a day", "days", 24 * 60 * 60),
        ("an hour", "hours", 60 * 60),
        ("a minute", "minutes", 60),
    ] {
        if seconds == size {
            return one.to_owned();
        }
        if seconds > size && seconds.is_multiple_of(size) {
            return format!("{} {many}", seconds / size);
        }
    }
    match seconds {
        1 => "a second".to_owned(),
        seconds => format!("{seconds} seconds"),
    }
}

fn bytes(number: u128) -> String {
    for (unit, shift) in [("GiB", 30), ("MiB", 20), ("KiB", 10)] {
        if number >= 1 << shift && number.is_multiple_of(1 << shift) {
            return format!("{} {unit}", number >> shift);
        }
    }
    match number {
        1 => "a byte".to_owned(),
        number => format!("{number} bytes"),
    }
}

struct Walk<'a> {
    sources: &'a Sources,
    direction: Direction,
    defaults: BTreeMap<&'static str, String>,
}

impl Walk<'_> {
    fn value(&self, scope: Scope<'_>, key: &str, ty: &Type, rows: &mut Vec<Row>) -> Vec<Pending> {
        self.typed(scope, key, ty, rows, &BTreeMap::new(), false)
    }

    fn typed(
        &self,
        scope: Scope<'_>,
        key: &str,
        ty: &Type,
        rows: &mut Vec<Row>,
        generics: &BTreeMap<String, Type>,
        defaulted: bool,
    ) -> Vec<Pending> {
        let Type::Path(path) = ty else {
            panic!("a field's type is not a path, which the table doesn't follow");
        };
        let last = path.path.segments.last().unwrap();
        let name = last.ident.to_string();
        if let Some(ty) = generics.get(&name) {
            return self.typed(scope, key, ty, rows, &BTreeMap::new(), defaulted);
        }
        match (name.as_str(), arguments(&last.arguments).as_slice()) {
            ("Option", [inner]) => {
                if let Type::Path(inner) = inner
                    && let Some(place) = self.sources.locate(scope, &segments(&inner.path))
                {
                    let defaults = self.sources.written(place, "Default").is_some();
                    assert!(
                        !defaults,
                        "`{key}` is an `Option` of a `{}` with a `Default` written by hand, which \
                         serde doesn't apply: give the field `#[serde(default)]` and that type",
                        place.def.name()
                    );
                }
                return self.typed(scope, key, inner, rows, generics, false);
            }
            ("Vec" | "BTreeSet", [inner]) => {
                return self.typed(scope, &format!("{key}[]"), inner, rows, generics, false);
            }
            ("BTreeMap", [named, inner]) => {
                let mut tabled = Vec::new();
                let grammar = self.typed(scope, key, named, &mut tabled, generics, false);
                assert!(tabled.is_empty(), "a map of `{key}` is keyed by a table");
                let grammar = grammar.into_iter().filter(|doc| !doc.text.is_empty());
                let mut docs: Vec<Pending> = (grammar)
                    .map(|doc| Pending {
                        text: format!("Each `<name>`: {}", doc.text),
                        ..doc
                    })
                    .collect();
                let at = format!("{key}.<name>");
                docs.extend(self.typed(scope, &at, inner, rows, generics, false));
                return docs;
            }
            _ => {}
        }
        let Some(place) = self.sources.find(scope, &path.path) else {
            return Vec::new();
        };
        assert!(
            matches!(last.arguments, PathArguments::None),
            "`{key}`'s type has generic arguments, which the table doesn't follow"
        );
        declared(place);
        let container = serde(place.def.attributes(), Level::Container);
        let converted = match self.direction {
            Direction::In => &container.try_from,
            Direction::Out => &container.into,
        };
        let mut docs = vec![Pending::of(place.scope(), place.def.attributes())];
        if let Some(form) = converted {
            let form = syn::parse_str(form).unwrap();
            docs.extend(self.value(place.scope(), key, &form, rows));
            return docs;
        }
        docs.extend(self.defined(place, &container, key, rows, defaulted));
        docs
    }

    fn defined(
        &self,
        place: &Place,
        container: &Serde,
        key: &str,
        rows: &mut Vec<Row>,
        defaulted: bool,
    ) -> Vec<Pending> {
        let scope = place.scope();
        let mut docs = Vec::new();
        let decoder = self.sources.decoder(place, self.direction);
        match &place.def {
            Def::Struct(item) => match &item.fields {
                Fields::Named(fields) if container.transparent => {
                    let named: Vec<&syn::Field> = fields.named.iter().collect();
                    let [field] = named[..] else {
                        panic!("`{}` is transparent with several fields", item.ident);
                    };
                    docs.push(Pending::of(scope, &field.attrs));
                    docs.extend(self.value(scope, key, &field.ty, rows));
                }
                Fields::Named(fields) => {
                    let generics = generic_defaults(&item.generics);
                    let fields = Fielded {
                        scope,
                        fields,
                        rename_all: container.rename_all.as_deref(),
                        decoder: decoder.as_ref(),
                    };
                    self.fields(key, &fields, rows, &generics);
                }
                Fields::Unnamed(fields) => {
                    assert_eq!(
                        fields.unnamed.len(),
                        1,
                        "`{}` holds several values",
                        item.ident
                    );
                    docs.extend(self.value(scope, key, &fields.unnamed[0].ty, rows));
                }
                Fields::Unit => panic!("`{}` holds no value", item.ident),
            },
            Def::Enum(item) => {
                let marked = (item.variants.iter()).any(|it| marked_default(&it.attrs));
                assert!(
                    !marked || defaulted,
                    "`{key}` is a `{}` with a `#[default]`, which serde doesn't apply here: give \
                     the field `#[serde(default)]`, or remove the `#[default]`",
                    item.ident
                );
                self.variants(scope, key, item, container, rows);
            }
            Def::Checked(..) => {}
        }
        docs
    }

    fn fields(
        &self,
        key: &str,
        fielded: &Fielded<'_>,
        rows: &mut Vec<Row>,
        generics: &BTreeMap<String, Type>,
    ) {
        let scope = fielded.scope;
        for field in &fielded.fields.named {
            let attributes = serde(&field.attrs, Level::Field);
            if attributes.flatten {
                let plain = self.plain_struct(scope, &field.ty);
                assert!(
                    plain || fielded.decoder.is_some(),
                    "`{key}` flattens other than a plain struct, which the table doesn't follow"
                );
                self.typed(scope, key, &field.ty, rows, generics, false);
                continue;
            }
            let name = field_name(field, fielded.rename_all);
            let key = joined(key, &name);
            plain(&field.attrs, &key);
            let own = self.own(scope, &field.attrs, &key);
            let inner = option(&field.ty);
            let mark = self.mark(fielded, &attributes, &name, &key, inner.is_some());
            let at = rows.len();
            rows.push(Row {
                key: key.clone(),
                mark,
                meaning: own,
            });
            let mut docs = Vec::new();
            if let Some(decoder) = &attributes.decoded_by {
                let module = (scope.krate.to_owned(), scope.module.to_vec());
                let found = (self.sources.fns.iter())
                    .find(|(at, name, _)| *at == module && name == decoder);
                let decoded = found.map(|(_, _, attrs)| self.sources.doc(scope, attrs));
                let decoded = decoded.filter(|doc| !doc.is_empty());
                assert!(
                    decoded.is_some(),
                    "`{decoder}` decodes `{key}`, but says nothing in a doc"
                );
                docs.extend(decoded);
            }
            let defaulted = attributes.default && option(&field.ty).is_none();
            let typed = match &attributes.decoded_by {
                Some(_) => self.decoded(scope, &key, &field.ty),
                None => self.typed(scope, &key, &field.ty, rows, generics, defaulted),
            };
            docs.extend(typed.iter().map(|doc| self.sources.pending(doc)));
            if self.direction == Direction::In {
                docs.extend(self.default(scope, field, &attributes, &key));
            }
            let meaning = &mut rows[at].meaning;
            for doc in docs.into_iter().filter(|doc| !doc.is_empty()) {
                meaning.push(' ');
                meaning.push_str(&doc);
            }
            assert!(
                mark != Mark::Null || meaning.contains("`null`"),
                "`{key}` may be `null`, but its doc doesn't say what `null` means"
            );
        }
        if let Some(keys) = fielded.decoder {
            let names: BTreeSet<String> = (fielded.fields.named.iter())
                .filter(|field| !serde(&field.attrs, Level::Field).flatten)
                .map(|field| field_name(field, fielded.rename_all))
                .collect();
            assert!(
                names == keys.keys().cloned().collect(),
                "`{key}`'s decoder's `keys!` names other keys than its fields"
            );
        }
    }

    /// The doc of the type of `key`, which `deserialize_with` decodes, so that it is one leaf.
    fn decoded(&self, scope: Scope<'_>, key: &str, ty: &Type) -> Vec<Pending> {
        let Type::Path(path) = option(ty).unwrap_or(ty) else {
            panic!("`{key}` is decoded as a type that isn't a path");
        };
        match self.sources.find(scope, &path.path) {
            None => Vec::new(),
            Some(
                place @ Place {
                    def: Def::Checked(..),
                    ..
                },
            ) => vec![Pending::of(place.scope(), place.def.attributes())],
            Some(
                place @ Place {
                    def: Def::Struct(item),
                    ..
                },
            ) if matches!(&item.fields, Fields::Unnamed(fields) if fields.unnamed.len() == 1) => {
                vec![Pending::of(place.scope(), place.def.attributes())]
            }
            Some(_) => panic!("`{key}` is decoded by hand as more than one value"),
        }
    }

    fn own(&self, scope: Scope<'_>, attributes: &[Attribute], key: &str) -> String {
        let own = self.sources.doc(scope, attributes);
        assert!(!own.is_empty(), "`{key}` is a key without a doc of its own");
        assert!(
            !own.to_lowercase().contains("default"),
            "`{key}`'s doc speaks of a default, which only serde's declaration may give"
        );
        own
    }

    fn plain_struct(&self, scope: Scope<'_>, ty: &Type) -> bool {
        let Type::Path(path) = ty else {
            return false;
        };
        self.sources.find(scope, &path.path).is_some_and(|place| {
            let container = serde(place.def.attributes(), Level::Container);
            matches!(&place.def, Def::Struct(item) if matches!(item.fields, Fields::Named(_)))
                && container.tag.is_none()
                && !container.untagged
                && !container.transparent
                && container.try_from.is_none()
                && container.into.is_none()
        })
    }

    fn mark(
        &self,
        fielded: &Fielded<'_>,
        attributes: &Serde,
        name: &str,
        key: &str,
        optional: bool,
    ) -> Mark {
        match (self.direction, fielded.decoder) {
            (Direction::In, Some(keys)) => {
                let Some(optional) = keys.get(name) else {
                    panic!("`{key}` is a field that its decoder's `keys!` doesn't name");
                };
                if *optional { Mark::Blank } else { Mark::Yes }
            }
            (Direction::In, None) => {
                let absent = optional && attributes.decoded_by.is_none();
                if attributes.default || absent {
                    Mark::Blank
                } else {
                    Mark::Yes
                }
            }
            (Direction::Out, _) if attributes.skipped_if => Mark::Blank,
            (Direction::Out, _) if optional => Mark::Null,
            (Direction::Out, _) => Mark::Yes,
        }
    }

    fn default(
        &self,
        scope: Scope<'_>,
        field: &syn::Field,
        attributes: &Serde,
        key: &str,
    ) -> Option<String> {
        let function = if let Some(function) = &attributes.default_from {
            let path: Vec<String> = function.split("::").map(str::to_owned).collect();
            self.sources.full(scope, &path)?.join("::")
        } else if attributes.default && option(&field.ty).is_none() {
            let Type::Path(path) = &field.ty else {
                panic!("`{key}` defaults to a type that the table can't name");
            };
            let name = path.path.segments.last().unwrap().ident.to_string();
            if EMPTY.contains(&name.as_str()) {
                return None;
            }
            match self.sources.find(scope, &path.path) {
                None => format!("{name}::default"),
                Some(place)
                    if matches!(place.def, Def::Enum(_))
                        && self.sources.written(place, "Default").is_none() =>
                {
                    return None;
                }
                Some(place) => format!("{}::{}::default", place.krate, place.def.name()),
            }
        } else {
            return None;
        };
        let Some(value) = self.defaults.get(function.as_str()) else {
            panic!("`{key}` defaults to `{function}`, which `defaults` doesn't call");
        };
        Some(format!("Defaults to {value}."))
    }

    fn variants(
        &self,
        scope: Scope<'_>,
        key: &str,
        item: &ItemEnum,
        container: &Serde,
        rows: &mut Vec<Row>,
    ) {
        let tagged = |marked| if marked { Mark::Yes } else { Mark::Blank };
        for (index, variant) in item.variants.iter().enumerate() {
            plain(&variant.attrs, &format!("{key}'s `{}`", variant.ident));
            let attributes = serde(&variant.attrs, Level::Variant);
            let name = attributes.rename.unwrap_or_else(|| {
                renamed(&variant.ident.to_string(), container.rename_all.as_deref())
            });
            let meaning = self.either(scope, index, variant);
            let inner = match &variant.fields {
                Fields::Unnamed(fields) => {
                    assert_eq!(
                        fields.unnamed.len(),
                        1,
                        "`{}` holds several values",
                        variant.ident
                    );
                    Some(&fields.unnamed[0].ty)
                }
                Fields::Named(_) | Fields::Unit => None,
            };
            let (row, at) = match (&container.tag, container.untagged, &variant.fields) {
                (Some(tag), _, _) => {
                    let row = joined(key, &format!("{tag} = \"{name}\""));
                    if let Some(inner) = inner
                        && let Some(choices) = self.untagged(scope, inner)
                    {
                        self.choices(key, &row, choices, rows);
                        continue;
                    }
                    (
                        (row, tagged(self.direction == Direction::Out)),
                        key.to_owned(),
                    )
                }
                (None, true, _) => ((key.to_owned(), Mark::Blank), key.to_owned()),
                (None, false, Fields::Unit) => {
                    ((format!("{key} = \"{name}\""), Mark::Blank), String::new())
                }
                (None, false, _) => ((joined(key, &name), Mark::Blank), joined(key, &name)),
            };
            let (row, mark) = row;
            let index = rows.len();
            rows.push(Row {
                key: row,
                mark,
                meaning,
            });
            let docs = match &variant.fields {
                Fields::Named(fields) => {
                    let fielded = Fielded {
                        scope,
                        fields,
                        rename_all: None,
                        decoder: None,
                    };
                    self.fields(&at, &fielded, rows, &BTreeMap::new());
                    Vec::new()
                }
                Fields::Unnamed(_) => self.value(scope, &at, inner.unwrap(), rows),
                Fields::Unit => Vec::new(),
            };
            self.append(&mut rows[index].meaning, &docs);
        }
    }

    fn append(&self, meaning: &mut String, docs: &[Pending]) {
        for doc in docs.iter().map(|doc| self.sources.pending(doc)) {
            if !doc.is_empty() {
                meaning.push(' ');
                meaning.push_str(&doc);
            }
        }
    }

    fn either(&self, scope: Scope<'_>, index: usize, variant: &syn::Variant) -> String {
        let either = if index == 0 { "Either" } else { "Or" };
        let either = if marked_default(&variant.attrs) {
            format!("{either}, the default")
        } else {
            either.to_owned()
        };
        let documented = self
            .sources
            .documented(scope, &variant.attrs, &variant.ident);
        format!("{either}: {documented}")
    }

    fn untagged<'s>(&'s self, scope: Scope<'_>, ty: &Type) -> Option<(&'s Place, &'s ItemEnum)> {
        let Type::Path(path) = ty else {
            return None;
        };
        let place = self.sources.find(scope, &path.path)?;
        let Def::Enum(item) = &place.def else {
            return None;
        };
        serde(&item.attrs, Level::Container)
            .untagged
            .then_some((place, item))
    }

    fn choices(
        &self,
        key: &str,
        row: &str,
        (place, item): (&Place, &ItemEnum),
        rows: &mut Vec<Row>,
    ) {
        let scope = place.scope();
        for (index, variant) in item.variants.iter().enumerate() {
            let either = if index == 0 { "Either" } else { "Or" };
            let documented = self
                .sources
                .documented(scope, &variant.attrs, &variant.ident);
            let at = rows.len();
            rows.push(Row {
                key: row.to_owned(),
                mark: if self.direction == Direction::Out {
                    Mark::Yes
                } else {
                    Mark::Blank
                },
                meaning: format!("{either}: {documented}"),
            });
            let Fields::Unnamed(fields) = &variant.fields else {
                panic!("`{}` isn't a variant of one value", variant.ident);
            };
            let docs = self.value(scope, key, &fields.unnamed[0].ty, rows);
            self.append(&mut rows[at].meaning, &docs);
        }
    }
}

struct Pending {
    krate: String,
    module: Vec<String>,
    text: String,
}

impl Pending {
    fn of(scope: Scope<'_>, attributes: &[Attribute]) -> Self {
        Self {
            krate: scope.krate.to_owned(),
            module: scope.module.to_vec(),
            text: doc(attributes),
        }
    }
}

struct Fielded<'a> {
    scope: Scope<'a>,
    fields: &'a FieldsNamed,
    rename_all: Option<&'a str>,
    decoder: Option<&'a BTreeMap<String, bool>>,
}

fn segments(path: &syn::Path) -> Vec<String> {
    (path.segments.iter())
        .map(|segment| segment.ident.to_string())
        .collect()
}

fn option(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else {
        return None;
    };
    let last = path.path.segments.last().unwrap();
    match (
        last.ident == "Option",
        arguments(&last.arguments).as_slice(),
    ) {
        (true, [inner]) => Some(inner),
        _ => None,
    }
}

fn arguments(arguments: &PathArguments) -> Vec<&Type> {
    match arguments {
        PathArguments::AngleBracketed(arguments) => (arguments.args.iter())
            .filter_map(|argument| match argument {
                GenericArgument::Type(ty) => Some(ty),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn generic_defaults(generics: &Generics) -> BTreeMap<String, Type> {
    (generics.params.iter())
        .filter_map(|param| match param {
            GenericParam::Type(param) => Some((param.ident.to_string(), param.default.clone()?.1)),
            _ => None,
        })
        .collect()
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap()
}

fn rust_files(path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return vec![path.to_owned()];
    }
    let mut files = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            files.extend(rust_files(&entry));
        } else if entry.extension().is_some_and(|extension| extension == "rs") {
            files.push(entry);
        }
    }
    files
}

fn joined(key: &str, name: &str) -> String {
    if key.is_empty() {
        name.to_owned()
    } else {
        format!("{key}.{name}")
    }
}

fn field_name(field: &syn::Field, rule: Option<&str>) -> String {
    let ident = field.ident.as_ref().unwrap().to_string();
    assert!(
        !ident.starts_with("r#"),
        "`{ident}` is a raw identifier, which the table doesn't follow"
    );
    let renamed = serde(&field.attrs, Level::Field).rename;
    renamed.unwrap_or_else(|| match rule {
        None | Some("snake_case") => ident,
        Some("lowercase") => ident.to_lowercase(),
        Some("kebab-case") => ident.replace('_', "-"),
        Some(rule) => panic!("the table follows no `rename_all = \"{rule}\"` of fields"),
    })
}

fn renamed(variant: &str, rule: Option<&str>) -> String {
    assert!(
        !variant.starts_with("r#"),
        "`{variant}` is a raw identifier, which the table doesn't follow"
    );
    let words = |separator: &str| {
        let mut name = String::new();
        for (at, c) in variant.char_indices() {
            if c.is_uppercase() && at > 0 {
                name.push_str(separator);
            }
            name.push(c.to_ascii_lowercase());
        }
        name
    };
    match rule {
        None => variant.to_owned(),
        Some("lowercase") => variant.to_lowercase(),
        Some("snake_case") => words("_"),
        Some("kebab-case") => words("-"),
        Some(rule) => panic!("the table follows no `rename_all = \"{rule}\"` of variants"),
    }
}

fn declared(place: &Place) {
    if let Def::Struct(syn::ItemStruct { generics, .. }) | Def::Enum(ItemEnum { generics, .. }) =
        &place.def
    {
        let declared = (generics.params.iter())
            .all(|param| matches!(param, GenericParam::Type(param) if param.default.is_some()));
        assert!(
            declared,
            "`{}` has a generic parameter without a default, which the table doesn't follow",
            place.def.name()
        );
    }
}

fn derives(attributes: &[Attribute], name: &str) -> bool {
    let mut derived = false;
    for attribute in attributes.iter().filter(|it| it.path().is_ident("derive")) {
        attribute
            .parse_nested_meta(|meta| {
                derived |= meta.path.segments.last().is_some_and(|it| it.ident == name);
                Ok(())
            })
            .unwrap();
    }
    derived
}

fn marked_default(attributes: &[Attribute]) -> bool {
    (attributes.iter()).any(|attribute| attribute.path().is_ident("default"))
}

#[derive(Clone, Copy)]
enum Level {
    Container,
    Field,
    Variant,
}

fn serde(attributes: &[Attribute], level: Level) -> Serde {
    let mut serde = Serde::default();
    for attribute in attributes.iter().filter(|it| it.path().is_ident("serde")) {
        attribute
            .parse_nested_meta(|meta| {
                let value = if meta.input.peek(syn::Token![=]) {
                    Some(meta.value()?.parse::<LitStr>()?.value())
                } else {
                    None
                };
                let name = meta.path.get_ident().unwrap().to_string();
                match (level, name.as_str()) {
                    (Level::Container, "rename_all") => serde.rename_all = value,
                    (Level::Container, "try_from") => serde.try_from = value,
                    (Level::Container, "into") => serde.into = value,
                    (Level::Container, "tag") => serde.tag = value,
                    (Level::Container, "untagged") => serde.untagged = true,
                    (Level::Container, "transparent") => serde.transparent = true,
                    (Level::Field, "default") => {
                        serde.default = true;
                        serde.default_from = value;
                    }
                    (Level::Container, "deny_unknown_fields" | "expecting") => {}
                    (Level::Field, "deserialize_with") => serde.decoded_by = value,
                    (Level::Field | Level::Variant, "rename") => serde.rename = value,
                    (Level::Field, "flatten") => serde.flatten = true,
                    (Level::Field, "skip_serializing_if") => serde.skipped_if = true,
                    _ => panic!("`#[serde({name})]` is an attribute that the table doesn't follow"),
                }
                Ok(())
            })
            .unwrap();
    }
    serde
}

fn doc(attributes: &[Attribute]) -> String {
    let lines: Vec<String> = (attributes.iter())
        .filter(|attribute| attribute.path().is_ident("doc"))
        .map(
            |attribute| match &attribute.meta.require_name_value().ok().map(|it| &it.value) {
                Some(Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(text),
                    ..
                })) => text.value().trim().to_owned(),
                _ => panic!("a doc is written as other than a string, which the table can't read"),
            },
        )
        .collect();
    let words: Vec<&str> = lines
        .iter()
        .flat_map(|line| line.split_whitespace())
        .collect();
    words.join(" ")
}
