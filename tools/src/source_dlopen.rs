//! Which shared objects a program can ask `dlopen` for.
//!
//! The modules are those of one program: its own, its libraries', and the
//! objects already taken for dlopen. The answer is what can arrive at
//! dlopen's first parameter (ir::reach): a string constant is a file the
//! program may load, null is the program itself, and anything else makes
//! the answer open, as does taking the address of dlopen or of a function
//! that hands its argument on to it. Open means that any shared object the
//! program can find may be loaded.

use std::collections::BTreeSet;

use crate::ir::{reach, Module};

#[derive(Default, Debug, PartialEq)]
pub struct Targets {
    pub names: BTreeSet<String>,
    pub open: BTreeSet<String>,
}

pub fn analyze(modules: &[&Module]) -> Targets {
    let mut out = Targets::default();
    let found = reach(modules, "dlopen", 0);
    for arrival in &found.arrivals {
        let (caller, callee) = (&arrival.caller, &arrival.callee);
        match arrival.arg.as_deref() {
            None => {
                out.open.insert(format!("{caller} calls {callee} without its file name argument"));
            }
            Some("null") => {}
            Some(arg) => match arg.strip_prefix('@').and_then(|g| modules[arrival.module].strings.get(g.trim_matches('"'))) {
                Some(text) => {
                    out.names.insert(text.clone());
                }
                None => {
                    out.open.insert(format!("{caller} passes {callee} a file name computed at run time"));
                }
            },
        }
    }
    for name in &found.escaped {
        out.open.insert(format!("the address of {name}, which loads a shared object, is taken"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(texts: &[&str]) -> Targets {
        let modules: Vec<Module> = texts.iter().map(|t| Module::parse(t)).collect();
        analyze(&modules.iter().collect::<Vec<_>>())
    }

    const LIBRARY: &str = "@.str = private unnamed_addr constant [13 x i8] c\"libkmod.so.2\\00\", align 1\n\
        @.str.1 = private unnamed_addr constant [9 x i8] c\"libz.so\\00\", align 1\n\
        define i32 @helper(ptr %0, ptr noundef %1, i32 %2, ...) {\n\
        \x20 %8 = tail call ptr @dlopen(ptr noundef %1, i32 noundef 4098) #84\n\
        \x20 ret i32 0\n\
        }\n\
        define internal void @kmod() {\n\
        \x20 %1 = tail call i32 (ptr, ptr, i32, ...) @helper(ptr noundef nonnull @dl, ptr noundef nonnull @.str, i32 noundef 7, ptr @sym)\n\
        \x20 %2 = call ptr @dlopen(ptr null, i32 2)\n\
        \x20 ret void\n\
        }\n\
        declare ptr @dlopen(ptr, i32)\n";

    #[test]
    fn constant_names_are_followed_through_helpers_and_modules() {
        let program = "@.name = private constant [9 x i8] c\"libz.so\\00\"\n\
            define i32 @main() {\n\
            \x20 %1 = call i32 (ptr, ptr, i32, ...) @helper(ptr null, ptr @.name, i32 1)\n\
            \x20 ret i32 0\n\
            }\n";
        let targets = of(&[LIBRARY, program]);
        assert!(targets.open.is_empty(), "{targets:?}");
        assert_eq!(targets.names.iter().collect::<Vec<_>>(), ["libkmod.so.2", "libz.so"]);
    }

    #[test]
    fn a_computed_name_or_an_escaping_loader_is_open() {
        let computed = "define void @load(ptr %p) {\n  %n = load ptr, ptr %p\n  %h = call ptr @dlopen(ptr %n, i32 1)\n  ret void\n}\n";
        assert_eq!(of(&[computed]).open.len(), 1);
        let escaping = format!("{LIBRARY}@table = global ptr @helper\n");
        assert_eq!(
            of(&[&escaping]).open.iter().collect::<Vec<_>>(),
            ["the address of helper, which loads a shared object, is taken"]
        );
        let none = "define void @f() {\n  ret void\n}\n";
        assert_eq!(of(&[none]), Targets::default());
    }
}
