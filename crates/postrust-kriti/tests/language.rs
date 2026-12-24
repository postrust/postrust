//! The language, construct by construct, over a small environment. What each
//! comes to was worked out from kriti-lang's source.

use postrust_kriti::{Environment, Error, ErrorKind, Position, Template, MAX_VALUE_DEPTH};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};

fn evaluated(template: &str) -> Result<Value, Error> {
    let body = json!({
        "a": {"b": [1, 2.5, {"c": null}], "x-y": "dash", "sp ace": 1, "in": 2},
        "name": "Ada",
        "yes": true,
        "none": null,
        "list": [3, 1, 2],
        "key": "name",
    });
    let environment = Environment::new().variable("$body", &body);
    Template::parse(template)?.evaluate(&environment)
}

fn is(template: &str, expected: Value) {
    match evaluated(template) {
        Ok(value) => assert_eq!(value, expected, "{template}"),
        Err(e) => panic!("{template}: {e}"),
    }
}

fn fails(template: &str, kind: ErrorKind, message: &str) {
    match evaluated(template) {
        Ok(value) => panic!("{template}: {value}"),
        Err(e) => {
            assert_eq!(e.kind, kind, "{template}: {e}");
            assert!(e.message.contains(message), "{template}: {e}");
        }
    }
}

#[test]
fn json_is_a_template_of_itself() {
    for text in [
        "null",
        " [ ] ",
        "{}",
        r#"{"a":{"b":{"c":[1,-2,3.5,1e3,true,false,null,""]}},"":0}"#,
        r#""a\"b\\c\b\f\n\r\t\u00e9 σ 🍣 { }""#,
        "\"\\ud83c\\udf63\"",
        "123456789012345678901234567890.123456789",
    ] {
        is(text, serde_json::from_str(text).unwrap());
    }
}

#[test]
fn what_is_written_otherwise_than_in_json() {
    is("# a comment\n1 # another", json!(1));
    is("007", json!(7));
    is("[-0012, 0]", json!([-12, 0]));
    is(r#""\{{ x }}""#, json!("{{ x }}"));
    // As Kriti has it, though JSON would drop the backslash.
    is(r#""a\/b""#, json!("a\\/b"));
    is("\"a\nb\"", json!("a\nb"));
    // The first of two.
    is(r#"{"a": 1, "a": 2}"#, json!({"a": 1}));
}

#[test]
fn a_path_is_looked_up() {
    is("$body.a.b", json!([1, 2.5, {"c": null}]));
    is("$body.a.b[2].c", json!(null));
    is("$body['a']['x-y']", json!("dash"));
    is("$body.a.x-y", json!("dash"));
    is("$body[\"a\"]['sp ace']", json!(1));
    is("$body[$body.key]", json!("Ada"));
    is("$body.list[1.0]", json!(1));
    is("$body.list[$body.list[2]]", json!(2));
    is("[1, 2][1]", json!(2));
    is(r#"({"a": 1}).a"#, json!(1));
    fails("$body.nope", ErrorKind::Attribute, "has no \"nope\"");
    fails(
        "$body.name.x",
        ErrorKind::Type,
        "an object and found a string",
    );
    fails(
        "$body.list.x",
        ErrorKind::Type,
        "an object and found an array",
    );
    fails("$body.list['x']", ErrorKind::Type, "found an array");
    fails("$body.list[$body.key]", ErrorKind::Type, "a whole number");
    fails("$body.list[3]", ErrorKind::Index, "no such item");
    fails("$body.list[-1]", ErrorKind::Index, "no such item");
    fails("$body.list[1.5]", ErrorKind::Type, "whole number");
    fails("$body[0]", ErrorKind::Type, "a string and found a number");
    fails("nope", ErrorKind::Name, "no variable \"nope\"");
}

#[test]
fn an_optional_path_is_null_where_there_is_nothing() {
    is("$body?.a.nope.more", json!(null));
    is("$body?.a.b[1]", json!(2.5));
    is("$body?.a['x-y']", json!("dash"));
    is("$body.none?.x", json!(null));
    is("$body.name.x?", json!(null));
    is("$body.nope.x?.y", json!(null));
    is("nope?", json!(null));
    is("$body?.list[9]", json!(null));
    is("$body?.list.x", json!(null));
    is("$body?.name.x", json!(null));
    is("$body?.a?.b?[0]", json!(1));
    is("$body?.a.none?.b ?? 3", json!(3));
    // Something that nothing can be looked up in is an error all the same,
    // and so is a key that is one.
    fails("$body.name?.x", ErrorKind::Type, "null and found a string");
    fails("$body.name?", ErrorKind::Type, "null and found a string");
    fails("$body?[nope]", ErrorKind::Name, "nope");
}

#[test]
fn a_word_of_the_language_is_no_key_after_a_dot() {
    fails("$body.a.in", ErrorKind::Parse, "written ['key']");
    fails("$body.true", ErrorKind::Parse, "written ['key']");
    fails("$body._id", ErrorKind::Parse, "found \"_\"");
    is("$body.a['in']", json!(2));
}

#[test]
fn operators_stand_between_two_atoms() {
    for (template, expected) in [
        ("1 == 1.0", true),
        ("$body.a == $body.a", true),
        (r#"{"a": 1, "b": 2} == {"b": 2, "a": 1.0}"#, true),
        ("[1] != [1, 2]", true),
        ("2 > 10", false),
        (r#""b" > "a""#, true),
        ("[1, 2] < [1, 3]", true),
        ("[1] <= [1, 0]", true),
        (r#"{"a": 2} > {"a": 1, "b": 0}"#, true),
        // Of two types: objects, arrays, strings, numbers, booleans, null.
        ("{} < []", true),
        (r#"[] < """#, true),
        (r#""z" < 0"#, true),
        ("1 > true", false),
        ("null > true", true),
        ("true && false", false),
        ("false || true", true),
        ("(true && true) && true", true),
        ("2 in $body.list", true),
        ("2.0 in $body.list", true),
        ("\"name\" in $body", true),
        ("\"nope\" in $body", false),
        ("null in [null]", true),
        // `not` takes all of what follows.
        ("not(true) && false", true),
        ("not true == false", true),
        ("(not(true)) && false", false),
    ] {
        is(template, json!(expected));
    }
    is("$body.none ?? 1", json!(1));
    is("$body.name ?? nope", json!("Ada"));
    is("false ?? 1", json!(false));
    for template in [
        "true && true && true",
        "size(\"a\") > 1",
        "1 == {{ 1 }}",
        "1 2",
    ] {
        fails(template, ErrorKind::Parse, "expected");
    }
    // Neither side is spared.
    fails("false && nope", ErrorKind::Name, "nope");
    fails("true || 1", ErrorKind::Type, "a boolean and found a number");
    fails("1 && true", ErrorKind::Type, "a boolean and found a number");
    fails("1 in {}", ErrorKind::Type, "a string and found a number");
    fails("1 in 1", ErrorKind::Type, "an array or an object");
}

#[test]
fn a_condition_gives_one_of_its_values() {
    let template =
        "{{ if $body.x }} 1 {{ elif $body.yes }} 2 {{ elif nope }} 3 {{ else }} 4 {{ end }}";
    fails(template, ErrorKind::Attribute, "\"x\"");
    is(&template.replace("$body.x", "false"), json!(2));
    is(&template.replace("$body.x", "true"), json!(1));
    is("{{ if false }} nope {{ else }} 4 {{ end }}", json!(4));
    is(
        "({{ if true }} {\"a\": 1} {{ else }} 0 {{ end }}).a",
        json!(1),
    );
    fails(
        "{{ if 1 }} 1 {{ else }} 2 {{ end }}",
        ErrorKind::Type,
        "a boolean",
    );
    fails("{{ if true }} 1 {{ end }}", ErrorKind::Parse, "\"else\"");
}

#[test]
fn a_range_gives_a_list() {
    is(
        "{{ range i, x := $body.list }} [{{ i }}, {{ x }}] {{ end }}",
        json!([[0, 3], [1, 1], [2, 2]]),
    );
    is("{{ range _, x := [] }} nope {{ end }}", json!([]));
    // What is further in counts, and is gone after.
    is(
        "[{{ range _, x := [1] }} {{ range x, _y := [5] }} x {{ end }} {{ end }}, 1]"
            .replace("_y", "y")
            .as_str(),
        json!([[[0]], 1]),
    );
    is("{{ range x, x := [5] }} x {{ end }}", json!([0]));
    is("{{ range _, $body := [5] }} $body {{ end }}", json!([5]));
    fails(
        "[{{ range _, x := [1] }} x {{ end }}, x]",
        ErrorKind::Name,
        "x",
    );
    fails(
        "{{ range _, x := {} }} x {{ end }}",
        ErrorKind::Type,
        "an array",
    );
    fails("{{ range x := [] }} x {{ end }}", ErrorKind::Parse, "\",\"");
}

#[test]
fn what_is_in_a_string_is_made_text_as_aeson_writes_it() {
    for (template, text) in [
        ("a{{ $body.name }}b{{ 1 }}", "aAdab1"),
        ("{{ 1 }}", "1"),
        ("{{ true }} {{ null }}", "true null"),
        ("{{ 0.05 }} {{ 1.50 }} {{ 1e3 }}", "5.0e-2 1.5 1000"),
        (
            "{{ {\"b\": [1, \"x\\u0008\\\"\"], \"a\": {} } }}",
            r#"{"a":{},"b":[1,"x\u0008\""]}"#,
        ),
        ("{{ \"in {{ $body.name }}\" }}", "in Ada"),
        ("{ {{ 1 }} }", "{ 1 }"),
        ("{{ $body.nope? ?? \"\" }}", ""),
    ] {
        is(&format!("\"{template}\""), json!(text));
    }
}

#[test]
fn the_functions() {
    for (template, expected) in [
        ("[empty({}), empty([]), empty(\" \\n\"), empty(0.0), empty(null)]", json!([true, true, true, true, true])),
        ("[empty({\"a\": 1}), empty([1]), empty(\"a\"), empty(1)]", json!([false, false, false, false])),
        ("[size({\"a\": 1}), size([1, 2]), size(\"né🍣\"), size(2.5), size(true), size(null)]", json!([1, 2, 3, 2.5, 1, 0])),
        ("[inverse(\"né\"), inverse([1, 2]), inverse(4), inverse(true), inverse(null), inverse({\"a\": 1})]", json!(["én", [2, 1], 0.25, false, null, {"a": 1}])),
        ("[head([1, 2]), head(\"éa\")]", json!([1, "é"])),
        ("[tail([1, 2]), tail(\"éa\"), tail([1])]", json!([[2], "a", []])),
        ("toLower(\"ÀΣ BΣ\")", json!("àσ bσ")),
        ("toUpper(\"straße\")", json!("STRASSE")),
        ("[toCaseFold(\"Straße\"), toCaseFold(\"ςΣ\"), toCaseFold(\"ẞ\")]", json!(["strasse", "σσ", "ss"])),
        ("toTitle(\"hELLO wORLD don't foo-bar 1st ǆ\")", json!("Hello World Don't Foo-bar 1St ǅ")),
        ("escapeUri(\"?a=b/c é~\")", json!("%3Fa%3Db%2Fc%20%C3%A9~")),
        ("fromPairs([[\"a\", 1], [\"b\", 2], [\"a\", 3]])", json!({"a": 3, "b": 2})),
        ("toPairs({\"b\": 2, \"a\": 1})", json!([["a", 1], ["b", 2]])),
        ("removeNulls([1, null, false])", json!([1, false])),
        ("[concat([[1], [2, 3]]), concat([\"a\", \"b\"]), concat([])]", json!([[1, 2, 3], "ab", []])),
        ("concat([{\"a\": 1, \"b\": 1}, {\"b\": 2}])", json!({"a": 1, "b": 2})),
        ("not (empty([1]))", json!(true)),
    ] {
        // Function calls are values, and so stand in a list as they are.
        is(template, expected);
    }
    for (template, message) in [
        ("empty(true)", "empty: it takes anything but a boolean"),
        ("inverse(3)", "no end"),
        ("inverse(0)", "no end"),
        ("head([])", "nothing in it"),
        ("tail(\"\")", "nothing in it"),
        ("head(1)", "an array or a string and was given a number"),
        ("toLower(1)", "a string and was given a number"),
        ("not 1", "not: it takes a boolean"),
        ("fromPairs([[1, 2]])", "an array of pairs"),
        ("toPairs([])", "an object"),
        ("removeNulls({})", "an array"),
        ("concat([1])", "only arrays"),
        ("concat([\"a\", [1]])", "only arrays"),
    ] {
        fails(template, ErrorKind::Function, message);
    }
    fails("nope(1)", ErrorKind::Name, "no function \"nope\"");
}

#[test]
fn a_host_adds_functions_and_cannot_replace_one() {
    let environment = Environment::new()
        .variable("who", "Ada")
        .function("greet", |who| match who.as_str() {
            Some(who) => Ok(json!(format!("Hello, {who}"))),
            None => Err("it takes a name".to_string()),
        })
        .function("size", |_| Ok(json!("mine")));
    let evaluate = |template: &str| Template::parse(template).unwrap().evaluate(&environment);
    assert_eq!(evaluate("greet(who)").unwrap(), json!("Hello, Ada"));
    assert_eq!(evaluate("size(who)").unwrap(), json!(3));
    let e = evaluate("[greet(1)]").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Function);
    assert_eq!(e.to_string(), "line 1, column 2: greet: it takes a name");
}

#[test]
fn an_error_says_where() {
    let at = |template: &str| evaluated(template).unwrap_err().position;
    let position = |line, column| Position { line, column };
    assert_eq!(at("{\n  \"é\": {{ $body.nope }}\n}"), position(2, 17));
    assert_eq!(at("[1,\n 2,\n ]"), position(3, 2));
    assert_eq!(at("{{ $body"), position(1, 9));
    assert_eq!(at("\"é\\q\""), position(1, 3));
    assert_eq!(at("1 & 2"), position(1, 3));

    // Without the quote that is put before it, whenever it is found out.
    let e = Template::parse_text("a{{ }}").unwrap_err();
    assert_eq!(e.position, position(1, 5));
    let e = Template::parse_text("a{{ b }}\n{{ c }}").unwrap();
    let e = e.evaluate(&Environment::new()).unwrap_err();
    assert_eq!(e.position, position(1, 5));
}

#[test]
fn an_error_has_nothing_of_the_data() {
    let body = json!({"secret": "hunter2", "list": ["hunter2"], "of": {"a": 1}});
    let environment = Environment::new().variable("$body", &body);
    for template in [
        "$body[$body.secret]",
        "$body.of[$body.secret]",
        "$body.secret.x",
        "$body.list[$body.secret]",
        "not $body.secret",
        "concat([$body.secret, 1])",
        "$body.secret && true",
        "fromPairs($body.list)",
    ] {
        let e = Template::parse(template).unwrap().evaluate(&environment);
        let e = e.unwrap_err();
        assert!(!format!("{e} {e:?}").contains("hunter2"), "{template}: {e}");
    }
    // Nor, when it cannot be parsed, of what is quoted in the template.
    for template in [
        "Bearer hunter2\" hunter{{",
        "hunter2 {{ 'hunter2' }}",
        "hunter2\\q",
    ] {
        let e = Template::parse_text(template).unwrap_err();
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }
    let template = Template::parse_text("Bearer hunter2").unwrap();
    assert!(!format!("{template:?} {environment:?}").contains("hunter2"));
}

#[test]
fn nothing_is_nested_without_end() {
    for (open, close) in [
        ("[", "]"),
        ("(", ")"),
        ("{{ ", " }}"),
        ("not ", ""),
        ("size(", ")"),
        ("a[", "]"),
        ("{\"a\": ", "}"),
        ("\"{{ ", " }}\""),
        ("{{ if ", " }} 1 {{ else }} 2 {{ end }}"),
        ("{{ range _, x := ", " }} 1 {{ end }}"),
    ] {
        let deep = |n: usize| format!("{}1{}", open.repeat(n), close.repeat(n));
        assert!(Template::parse(&deep(40)).is_ok(), "{open}");
        // As deep as may be, there is stack to evaluate it, if to an error.
        let deepest = (0..=128).rev().find_map(|n| Template::parse(&deep(n)).ok());
        let _ = deepest
            .unwrap()
            .evaluate(&Environment::new().variable("a", json!([1, 1])));
        for template in [deep(100_000), open.repeat(100_000)] {
            let e = Template::parse(&template).unwrap_err();
            assert_eq!(e.kind, ErrorKind::Limit, "{open}: {e}");
        }
    }
    // As deep as may be, and evaluated.
    let deep = format!("{}1{}", "[".repeat(127), "]".repeat(127));
    assert!(evaluated(&deep).is_ok());
    // Long is not deep.
    let long = format!("$body?{}", ".a".repeat(100_000));
    is(&long, json!(null));
    let long = format!(
        "{{{{ if false }}}} 1 {} {{{{ else }}}} 2 {{{{ end }}}}",
        "{{ elif false }} 1".repeat(10_000)
    );
    is(&long, json!(2));

    let deep = (0..MAX_VALUE_DEPTH).fold(json!(1), |value, _| json!([value]));
    let environment = Environment::new()
        .variable("deep", &deep)
        .variable("other", json!(1));
    let evaluate = |template: &str| Template::parse(template).unwrap().evaluate(&environment);
    assert_eq!(evaluate("deep?").unwrap_err().kind, ErrorKind::Limit);
    assert_eq!(evaluate("other").unwrap(), json!(1));

    let deep = (1..MAX_VALUE_DEPTH).fold(json!(1), |value, _| json!([value]));
    let environment = Environment::new().variable("deep", &deep);
    let evaluate = |template: &str| Template::parse(template).unwrap().evaluate(&environment);
    assert_eq!(evaluate("deep == deep").unwrap(), json!(true));
    assert_eq!(
        evaluate("size(\"{{ inverse(deep) }}\")").unwrap(),
        json!(511)
    );
}

#[test]
fn no_more_is_made_than_is_allowed() {
    let list = json!(vec![1; 10_000]);
    let environment = Environment::new().variable("list", &list).limit(1_000_000);
    let evaluate = |template: &str| Template::parse(template).unwrap().evaluate(&environment);
    assert_eq!(evaluate("size(list)").unwrap(), json!(10_000));
    assert_eq!(evaluate("list").unwrap(), list);
    for template in [
        "{{ range _, a := list }} {{ range _, b := list }} 1 {{ end }} {{ end }}",
        "{{ range _, a := list }} list {{ end }}",
        "{{ range _, a := list }} \"{{ list }}\" {{ end }}",
        "{{ range _, a := list }} {{ list == list }} {{ end }}",
        "{{ range _, a := list }} {{ 2 in list }} {{ end }}",
        "{{ range _, a := list }} size(inverse(list)) {{ end }}",
        // A `?` does not go on after it.
        "({{ range _, a := list }} list {{ end }})?",
    ] {
        assert_eq!(
            evaluate(template).unwrap_err().kind,
            ErrorKind::Limit,
            "{template}"
        );
    }
}

/// Every piece of the language in every order is a value or an error.
#[test]
fn nothing_panics() {
    const PIECES: &[&str] = &[
        "{{", "}}", "{", "}", "[", "]", "(", ")", "\"", "'", "\\", "\\u", "\\ud83c", "$", "$body",
        ".", "?", "??", ":", ":=", ",", "_", "-", "0", "1.5e", "e9", "é", "🍣", "#", "\n", " ",
        "if", "elif", "else", "end", "range", "in", "not", "null", "true", "size(", "tail(",
        "inverse(", "==", "<", "&&", "a",
    ];
    // A fixed sequence, so that a failure can be had again.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    let body = json!({"a": [1, "é", {}], "e9": ""});
    let environment = Environment::new()
        .variable("$body", &body)
        .variable("$", json!([0]));
    let mut values = 0;
    for _ in 0..200_000 {
        let template: String = (0..=next(9)).map(|_| PIECES[next(PIECES.len())]).collect();
        let parsed = [Template::parse(&template), Template::parse_text(&template)];
        for template in parsed.into_iter().flatten() {
            values += usize::from(template.evaluate(&environment).is_ok());
        }
    }
    assert!(values > 1000, "{values}");
}
