# postrust-webhook-transform

Hasura's REST connectors, `request_transform` and `response_transform`: [Kriti](../postrust-kriti) templates that change the request a webhook is sent, and what its answer is read as.

It is the part that [`postrust-actions`](../postrust-actions) and [`postrust-events`](../postrust-events) share, and is not published. Configure transforms through either of those; their READMEs say when a transform is evaluated and what a failure leads to, which is not the same for both.

```rust
use postrust_webhook_transform::RequestTransform;

let transform = RequestTransform::new()
    .method("PUT")
    .url("{{$base_url}}/users/{{$body.input.id}}")
    .query("as", "{{$session_variables['x-hasura-user-id']}}")
    .body(r#"{"name": {{$body.input.name}}}"#)
    .remove_header("x-internal");
```

Both types can be read from Hasura's metadata, in version 1 or 2, and are written in version 2. A key that is not known is an error.

| `RequestTransform` | |
|---|---|
| `method` | Not a template |
| `url` | In place of the webhook's. **A query in it is not sent**: that is what the next two are for |
| `query`, or `query_string` | In place of the query of the webhook's URL, which is sent otherwise. One that comes to `null` is left out |
| `body`, `form` or `remove_body` | JSON, a form, or nothing. The `Content-Type` stays `application/json` until a `header` says otherwise |
| `header`, `remove_header` | `header` replaces one of that name |

Every template of a request sees it as it was before any of them.

## What holds for both plugins

- **A URL a template made** is `http` or `https`, has a host, no `@` before its path and no `.` or `..` in it. It is refused and not mended.
- **One whose template uses `$base_url`** is at the webhook's own scheme, host and port. Without that, `{{$base_url}}{{$body.path}}` would let the data lengthen the host's name and have the request, credentials and all, go elsewhere. One that does not use it can name any host, so write the host out.
- **`Content-Length`, `Transfer-Encoding` and `Connection`** cannot be added, nor `CONNECT` be the method.
- **A template cannot see** the configured headers or the environment.
- **No error has a value in it**: it names the template, the place and what is wrong.

These are stricter than Hasura, which was checked at graphql-engine v2.48.1. The plugins' READMEs list every difference.

## License

MIT
