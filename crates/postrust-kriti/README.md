# postrust-kriti

The [Kriti](https://github.com/hasura/kriti-lang) template language in Rust: JSON with templates in it, evaluated over other JSON. Hasura's REST connectors are written in it, and [`postrust-webhook-transform`](../postrust-webhook-transform) uses this crate for them, on behalf of actions and event triggers.

It is not published yet. It depends on `serde_json` and `thiserror` alone.

```rust
use postrust_kriti::{Environment, Template};
use serde_json::json;

let template = Template::parse(
    r#"{
        "name": {{ $body.user.name }},
        "greeting": "Hello, {{ toTitle($body.user.name) }}",
        "first": {{ $body?.tags[0] ?? "none" }}
    }"#,
)?;
let body = json!({"user": {"name": "ada"}});
let environment = Environment::new().variable("$body", &body);
assert_eq!(
    template.evaluate(&environment)?,
    json!({"name": "ada", "greeting": "Hello, Ada", "first": "none"})
);
# Ok::<(), postrust_kriti::Error>(())
```

| | |
|---|---|
| `Template::parse` | A template of any value. Parse once, evaluate often |
| `Template::parse_text` | The inside of a string: `{{$base_url}}/users/{{$body.id}}`, as Hasura has URLs and headers |
| `Template::mentions` | Whether a variable is used at all |
| `Environment::variable` | A value under a name, borrowed or owned |
| `Environment::function` | A function of your own, of one argument. It cannot replace one of the language |
| `Environment::limit` | How much one evaluation may do, 32 MiB or so unless given |

An `Error` has a `kind`, a `position` (line and column, from 1) and a `message`, which never has a value of the data or of a string in the template in it.

## The language

| | |
|---|---|
| Values | JSON, with `# comments`, and an expression wherever a value can stand, in `{{ }}` or not |
| In a string | `"a {{ x }} b"`. A string goes in as it is, anything else as JSON. `\{` is a brace |
| Paths | `$body.a.b`, `$body['any key']`, `$body[x]`, `list[0]`. An error where there is nothing |
| Optional paths | `$body?.a.b`: null where there is nothing |
| Conditions | `{{ if a }} 1 {{ elif b }} 2 {{ else }} 3 {{ end }}`, always with an `else` |
| Loops | `{{ range i, x := list }} {{ x }} {{ end }}`, with `_` for an index that is not needed |
| Operators | `==` `!=` `<` `>` `<=` `>=` `&&` <code>&#124;&#124;</code> `in` `??` |
| Functions | `not` `empty` `size` `inverse` `head` `tail` `toCaseFold` `toLower` `toUpper` `toTitle` `escapeUri` `fromPairs` `toPairs` `removeNulls` `concat` |

Some of it surprises, and is as it is in Kriti:

- An operator stands between two atoms: `(a && b) && c` and `(size(x)) > 1` need their parentheses.
- `not(a) && b` is `not (a && b)`.
- `&&` and `||` evaluate both sides. `??` evaluates the right one only when the left is null.
- `if`, `end`, `in`, `null` and the like are no key after a dot, and neither is one that starts with `_`: `$body['_id']`.
- Any two values can be compared: objects are less than arrays, then strings, numbers, booleans and null.
- Of a key that an object has twice, the first counts.
- A number in a string is written as Haskell does: `0.05` is `5.0e-2`.

## Limits

Nothing panics, whatever the template or the data. A template may be nested 128 levels deep and a variable's value 256. What an evaluation reads, compares and makes is counted, so that a `range` in a `range` over a list somebody sent ends with an error.

## Differences from Kriti

Checked against the source of the version Hasura graphql-engine 2.48.1 is built with (`Lexer.x`, `Grammar.y`, `Eval.hs`, `CustomFunctions.hs`), and with its own examples, which are in `tests/kriti-lang` under their own licence.

- The limits above. Reaching one is an error that `?` does not turn into null.
- `tail` of nothing is an error with a place. There it is an exception.
- `inverse` of a number whose inverse has no end, `1/3`, is an error, as it is in Hasura. So is one with more digits than 128 bits have.
- A character written as two escapes, `\ud83c\udf63`, is read. There it is an error.
- Positions count from 1, and the messages are others.
- Upper and lower case are those of Rust's version of Unicode.

## Tests

```bash
cargo test --package postrust-kriti
```
