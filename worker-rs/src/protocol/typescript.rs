//! Generates the types of the messages for the Node library, which exchanges them as JSON.

use super::{OwnerNotification, RequestBody, ResponseData, WorkerNotification};
use std::any::TypeId;
use std::collections::{BTreeMap, HashSet};
use std::marker::PhantomData;
use std::{env, fs};
use ts_rs::{Config, TypeVisitor, TS};

const PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../node/src/workerProtocol.ts");

/// If set, the file is written rather than checked.
const UPDATE_ENV: &str = "UPDATE_TYPESCRIPT";

const HEADER: &str =
    "// Generated from `worker-rs/src/protocol.rs`, do not edit it. To update it run:
//
//     UPDATE_TYPESCRIPT=1 cargo test -p mediasoup-worker --lib typescript
";

/// Declarations of the visited types and of those that they depend on, by name.
struct Declarations {
    config: Config,
    visited: HashSet<TypeId>,
    declarations: BTreeMap<String, String>,
}

impl TypeVisitor for Declarations {
    fn visit<T: TS + 'static + ?Sized>(&mut self) {
        if !self.visited.insert(TypeId::of::<T>()) {
            return;
        }

        // Others, such as primitive types and lists, are not declared.
        if T::output_path().is_some() {
            let name = T::ident(&self.config);
            let declaration = format(&T::decl(&self.config));

            if let Some(other) = self.declarations.insert(name.clone(), declaration.clone()) {
                assert_eq!(other, declaration, "there are two types named {name}");
            }
        }

        T::visit_dependencies(self);
        T::visit_generics(self);
    }
}

/// Removes the comments, which are the ones in the Rust code, and writes each variant of an enum in
/// its own line.
fn format(declaration: &str) -> String {
    let mut output = String::new();

    for (index, part) in declaration.split("/**").enumerate() {
        let part = match index {
            0 => part,
            _ => part.split_once("*/").unwrap().1,
        };

        output.push_str(part.trim_matches('\n'));
    }

    output.replace(" | { \"", "\n\t| { \"")
}

/// What to take a type for if serde gives a default value to all its fields.
pub(super) struct Partial<T>(PhantomData<T>);

impl<T: TS> TS for Partial<T> {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(config: &Config) -> String {
        format!("Partial<{}>", T::name(config))
    }

    fn inline(config: &Config) -> String {
        Self::name(config)
    }

    fn visit_generics(visitor: &mut impl TypeVisitor)
    where
        Self: 'static,
    {
        visitor.visit::<T>();
    }
}

fn generate() -> String {
    let mut declarations = Declarations {
        // They are plain numbers in JSON.
        config: Config::new().with_large_int("number"),
        visited: HashSet::new(),
        declarations: BTreeMap::new(),
    };

    declarations.visit::<RequestBody>();
    declarations.visit::<OwnerNotification>();
    declarations.visit::<ResponseData>();
    declarations.visit::<WorkerNotification>();

    let mut output = HEADER.to_string();

    for declaration in declarations.declarations.values() {
        output.push_str("\nexport ");
        output.push_str(declaration);
        output.push('\n');
    }

    output
}

#[test]
fn typescript_types_are_up_to_date() {
    let generated = generate();

    if env::var_os(UPDATE_ENV).is_some() {
        fs::write(PATH, &generated).unwrap();
    }

    assert!(
        fs::read_to_string(PATH).unwrap() == generated,
        "node/src/workerProtocol.ts must be updated, see how in its first lines",
    );
}
