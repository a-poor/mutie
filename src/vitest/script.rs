//! Finds how a project runs Vitest from its `test` script, without running the script.
use std::collections::BTreeMap;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
}

impl Command {
    /// Files named by options that change which tests run.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.arguments
            .iter()
            .enumerate()
            .filter_map(|(index, argument)| {
                let (name, value) = match argument.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (argument.as_str(), None),
                };
                matches!(name, "--config" | "-c" | "--workspace")
                    .then(|| value.or(self.arguments.get(index + 1).map(String::as_str)))
                    .flatten()
            })
    }
}

/// Options Mutie sets itself, or that only change how results are shown.
const OWN_OPTIONS: &[&str] = &[
    "--run",
    "--watch",
    "-w",
    "--no-watch",
    "--ui",
    "--open",
    "--coverage",
    "--reporter",
    "--outputFile",
    "--bail",
    "--changed",
];

/// The arguments of the script's `vitest` command, or `None` if it has no plain one.
/// `tsc --noEmit && vitest run unit` gives `unit`; `turbo run test` gives `None`.
pub fn vitest(script: &str) -> Option<Command> {
    commands(script)?.into_iter().find_map(parse)
}

fn parse(words: Vec<String>) -> Option<Command> {
    let mut words = words.into_iter().peekable();
    let mut environment = BTreeMap::new();
    while let Some(word) = words.peek() {
        match word.split_once('=') {
            Some((name, value)) if is_variable(name) => {
                environment.insert(name.to_owned(), value.to_owned());
            }
            _ if matches!(word.as_str(), "cross-env" | "npx") => {}
            _ => break,
        }
        words.next();
    }
    if words.next()? != "vitest" {
        return None;
    }
    let subcommand = words.peek().map(String::as_str);
    if matches!(subcommand, Some("run" | "watch" | "dev")) {
        words.next();
    } else if matches!(subcommand, Some("bench" | "list" | "related" | "init")) {
        return None;
    }
    let mut arguments = Vec::new();
    while let Some(word) = words.next() {
        let name = word.split('=').next().unwrap_or(&word);
        let own = name.split('.').next().unwrap_or(name);
        if !OWN_OPTIONS.contains(&own) {
            arguments.push(word);
        } else if matches!(own, "--reporter" | "--outputFile" | "--bail") && !word.contains('=') {
            words.next(); // the option's value
        }
    }
    Some(Command {
        arguments,
        environment,
    })
}

fn is_variable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Split a script into commands and words. Anything that needs a real shell, such as
/// a variable, a pipe or an unquoted `*`, gives `None`.
fn commands(script: &str) -> Option<Vec<Vec<String>>> {
    let mut commands = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut characters = script.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match characters.next()? {
                        end if end == character => break,
                        '$' | '`' | '\\' if character == '"' => return None,
                        inner => word.push(inner),
                    }
                }
            }
            '&' | ';' => {
                if character == '&' && characters.next() != Some('&') {
                    return None;
                }
                commands.last_mut()?.extend(word.take());
                commands.push(Vec::new());
            }
            '|' | '<' | '>' | '$' | '`' | '\\' | '(' | ')' | '{' | '}' | '*' | '?' | '[' | ']'
            | '~' | '#' | '!' | '\n' => return None,
            ' ' | '\t' => commands.last_mut()?.extend(word.take()),
            _ => word.get_or_insert_default().push(character),
        }
    }
    commands.last_mut()?.extend(word.take());
    Some(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_chooses_tests_and_drops_what_mutie_controls() {
        for (script, expected) in [
            ("vitest", ""),
            ("vitest run", ""),
            ("vitest --watch=false --coverage", ""),
            ("vitest run src/tests", "src/tests"),
            ("vitest test", "test"),
            (
                "vitest run unit --config __tests__/vitest.config.ts --coverage.all",
                "unit --config __tests__/vitest.config.ts",
            ),
            (
                "tsc --noEmit && vitest run --project node",
                "--project node",
            ),
            ("npx vitest run --reporter verbose a", "a"),
            ("vitest run --outputFile=x.json 'a b'", "a b"),
            ("npm run build; vitest run --typecheck", "--typecheck"),
        ] {
            let command = vitest(script).unwrap_or_else(|| panic!("{script}"));
            assert_eq!(command.arguments.join(" "), expected, "{script}");
        }
        let command = vitest("cross-env TZ=UTC NODE_ENV=test vitest run -c=a.ts").unwrap();
        assert_eq!(
            command.environment.into_iter().collect::<Vec<_>>(),
            [
                ("NODE_ENV".into(), "test".into()),
                ("TZ".into(), "UTC".into())
            ]
        );
        let command = vitest("vitest --config a.ts -c=b.ts --workspace").unwrap();
        assert_eq!(command.files().collect::<Vec<_>>(), ["a.ts", "b.ts"]);
    }

    #[test]
    fn leaves_scripts_that_need_a_shell_or_another_tool() {
        for script in [
            "",
            "turbo run test",
            "pnpm run '/^test:.*/'",
            "vp test",
            "node --test",
            "vitest run src/**/*.test.ts",
            "vitest run $FILES",
            "vitest run | tee log",
            "vitest bench",
            "vitest run 'unfinished",
            "echo vitest",
        ] {
            assert_eq!(vitest(script), None, "{script}");
        }
    }
}
