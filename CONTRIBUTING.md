# Contributing to Postrust

Thank you for your interest in contributing to Postrust! This document provides guidelines and information for contributors.

## Table of Contents

- [Code of Conduct](#code-of-conduct)
- [Getting Started](#getting-started)
- [Development Setup](#development-setup)
- [Making Changes](#making-changes)
- [Pull Request Process](#pull-request-process)
- [Coding Standards](#coding-standards)
- [Testing](#testing)
- [Documentation](#documentation)
- [Releasing](#releasing)

## Code of Conduct

This project has a [Code of Conduct](CODE_OF_CONDUCT.md). By taking part you are expected to uphold it. Report unacceptable behaviour to [founder@postrust.org](mailto:founder@postrust.org).

## Getting Started

### Prerequisites

- Rust 1.94 or later (the declared MSRV, checked in CI)
- Docker and Docker Compose (for running tests with PostgreSQL)
- Git

### Fork and Clone

1. Fork the repository on GitHub
2. Clone your fork locally:
   ```bash
   git clone https://github.com/YOUR_USERNAME/postrust.git
   cd postrust
   ```
3. Add the upstream remote:
   ```bash
   git remote add upstream https://github.com/postrust/postrust.git
   ```

## Development Setup

### Quick Start

```bash
# Install Rust (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Build the project
cargo build

# Run the tests that need nothing but a compiler
cargo test

# Run everything, including the tests that need PostgreSQL
./scripts/test.sh
```

`cargo test` on its own is expected to report a long list of ignored tests.
See [Testing](#testing).

### Running the Server Locally

```bash
# Start PostgreSQL (docker-compose.yml needs an untracked .env first:
# cp .env.example .env, then fill in every value). A postgres_data volume
# from before .env keeps its old superuser password and has no authenticator
# role: recreate it with `docker-compose down -v` (deletes local dev data).
docker-compose up -d postgres

# Set environment variables
set -a; . ./.env; set +a
export DATABASE_URL="postgres://postgres:$POSTGRES_PASSWORD@127.0.0.1:5432/postrust_test"
export PGRST_DB_ANON_ROLE="web_anon"
export PGRST_JWT_SECRET="your-secret-key"

# Run the server
cargo run -p postrust-server
```

### IDE Setup

We recommend using VS Code or RustRover with the following extensions:
- rust-analyzer
- Even Better TOML
- crates

## Making Changes

### Branch Naming

Use descriptive branch names:
- `feature/add-graphql-support`
- `fix/jwt-validation-error`
- `docs/update-api-examples`
- `refactor/query-builder`

### Commit Messages

Follow conventional commits format:

```
type(scope): description

[optional body]

[optional footer]
```

Types:
- `feat`: New feature
- `fix`: Bug fix
- `docs`: Documentation changes
- `style`: Code style changes (formatting, etc.)
- `refactor`: Code refactoring
- `test`: Adding or updating tests
- `chore`: Maintenance tasks

Examples:
```
feat(auth): add support for RS256 JWT algorithm
fix(query): handle null values in IN operator
docs(readme): add AWS Lambda deployment example
```

## Pull Request Process

1. **Create a feature branch** from `main`:
   ```bash
   git checkout -b feature/your-feature
   ```

2. **Make your changes** and commit them with descriptive messages

3. **Ensure tests pass**:
   ```bash
   cargo test --all
   cargo clippy --all -- -D warnings
   cargo fmt --all -- --check
   ```

4. **Update documentation** if needed

5. **Push your branch** and create a Pull Request

6. **Address review feedback** and update your PR as needed

### PR Checklist

- [ ] Tests added/updated for new functionality
- [ ] Documentation updated (README, doc comments)
- [ ] Commit messages follow conventions
- [ ] All tests pass locally
- [ ] No clippy warnings
- [ ] Code formatted with `cargo fmt`

## Coding Standards

### Rust Style

- Follow the [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/)
- Use `cargo fmt` for formatting
- Use `cargo clippy` for linting
- Document public APIs with doc comments

### Code Organization

```
crates/
├── postrust-core/      # Core library
│   ├── api_request/    # Request parsing
│   ├── schema_cache/   # Database introspection
│   ├── plan/           # Query planning
│   └── query/          # SQL generation
├── postrust-sql/       # SQL builder
├── postrust-auth/      # Authentication
├── postrust-response/  # Response formatting
├── postrust-engine/    # REST request pipeline
├── postrust-server/    # HTTP server
├── postrust-lambda/    # Lambda adapter
└── postrust-worker/    # Workers adapter
```

### Error Handling

- Use `thiserror` for error types
- Provide meaningful error messages
- Include context in error chains
- Map database errors to appropriate HTTP status codes

### SQL Safety

- **Always** use parameterized queries
- Never concatenate user input into SQL strings
- Use `escape_ident` for identifiers
- Use `SqlParam` for values

```rust
// Good
frag.push_param(user_input);

// Bad - Never do this!
frag.push(&format!("'{}'", user_input));
```

## Testing

### Running Tests

Around 121 tests are `#[ignore]`d because they need a live PostgreSQL, so a
plain `cargo test` reports them as ignored and passes without touching a
database. That is expected, and it is not the whole suite.

`scripts/test.sh` runs the whole thing: it starts the Compose PostgreSQL, waits
for it, loads `scripts/init-db.sql` and `scripts/test-fixtures.sql`, and then
runs both the ordinary and the ignored passes.

```bash
# Everything, database included
./scripts/test.sh

# Just the tests that need no database
cargo test --all

# Specific crate
cargo test -p postrust-core

# With output
cargo test -- --nocapture

# With coverage (requires cargo-tarpaulin)
cargo tarpaulin --out Html
```

### Writing Tests

- Place unit tests in the same file as the code
- Use `#[cfg(test)]` module
- Test both success and error cases
- Use descriptive test names

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple_filter() {
        let result = parse_filter("name=eq.John").unwrap();
        assert_eq!(result.field, "name");
        assert_eq!(result.operator, "eq");
    }

    #[test]
    fn test_parse_invalid_filter_returns_error() {
        let result = parse_filter("invalid");
        assert!(result.is_err());
    }
}
```

### Integration Tests

Integration tests requiring a database should:
- Use Docker Compose to start PostgreSQL
- Use the `scripts/init-db.sql` schema
- Clean up after themselves

Two things are easy to miss here, and `scripts/test.sh` exists so you do not
have to remember either. A database-backed test is `#[ignore]`d, so it does not
run without `-- --ignored`; and it reads fixtures, so an empty database is not
enough.

```bash
# Or just: ./scripts/test.sh

set -a; . ./.env; set +a   # see .env.example
docker-compose up -d postgres

# Schema and fixtures -- without these the ignored tests fail on missing data
export PGPASSWORD="$POSTGRES_PASSWORD"
for f in scripts/init-db.sql scripts/test-fixtures.sql; do
  docker-compose exec -T postgres psql -q -v ON_ERROR_STOP=1 \
    -U postgres -d postrust_test < "$f"
done

export DATABASE_URL="postgres://postgres:$POSTGRES_PASSWORD@127.0.0.1:5432/postrust_test"

cargo test --workspace                                  # ordinary tests
cargo test --workspace --lib --bins --tests -- --ignored  # database-backed
```

Two tests need an ACME test CA rather than a database and stay ignored even
then; `scripts/acme/run.sh` runs those.

## Documentation

### Code Documentation

- Document all public APIs
- Include examples in doc comments
- Use `///` for item docs, `//!` for module docs

```rust
/// Parse a filter expression from a query parameter.
///
/// # Arguments
///
/// * `input` - The filter string (e.g., "name=eq.John")
///
/// # Returns
///
/// Returns a `Filter` on success, or an error if parsing fails.
///
/// # Examples
///
/// ```
/// let filter = parse_filter("age=gt.21").unwrap();
/// assert_eq!(filter.operator, "gt");
/// ```
pub fn parse_filter(input: &str) -> Result<Filter, ParseError> {
    // ...
}
```

### README and Guides

- Keep README.md up to date
- Add examples for new features
- Update configuration docs for new options

## Releasing

A release is a version bump merged to `main`, and then a tag: `v4.0.1` for the
workspace, which publishes the crates, the images and the GitHub Release.

Its notes are written in `CHANGELOG.md`, in the same pull request, under
`## <version>`. Say in a few sentences what the release is and who should take
it, then, under `### Upgrading`, what somebody has to change to take it: a
setting, a client that reads an answer that changed, a crate's API. Where there
is nothing to do, say that. The release workflow puts the section at the top of
the GitHub Release, and stops before it publishes anything if the section or its
`### Upgrading` is missing. To see what it will publish:

```bash
scripts/release-notes.sh 4.0.1
```

## Questions?

- Open a [GitHub Issue](https://github.com/postrust/postrust/issues) for bugs or feature requests
- Start a [Discussion](https://github.com/postrust/postrust/discussions) for questions

Thank you for contributing!
