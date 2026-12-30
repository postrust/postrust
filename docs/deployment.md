# Deployment

Postrust is one stateless process: give it a database URL and run as many copies
as you need.

| Where | Start with |
|---|---|
| Anywhere containers run | [Docker](#docker) |
| Kubernetes | [The Helm chart](#helm-chart) |
| A virtual machine | [systemd](#standalone-server) |
| Serverless, with GraphQL | [AWS Lambda](#aws-lambda) |
| At the edge, REST only | [Cloudflare Workers](./workers.md) |
| A hosted platform | [Fly.io](#flyio), [Railway](#railway), [Render](#render), [DigitalOcean](#digitalocean-app-platform) |

Whichever it is, `DATABASE_URL`, `PGRST_DB_SCHEMAS`, `PGRST_DB_ANON_ROLE` and
`PGRST_JWT_SECRET` are what it needs. See [Configuration](./configuration.md).

## Docker

Images are published to Docker Hub, in two variants of each build:

| | |
|---|---|
| `postrust/postrust:5.1.0` | Debian base |
| `postrust/postrust:5.1.0-alpine` | Alpine base -- much smaller |

`latest` and `latest-alpine` track the newest stable release and never a
prerelease. A minor tag such as `4.0` follows
the newest patch of that minor.

Debian is the default because it is the variant the published throughput
figures were measured on. The Alpine image is a musl build of the same source;
prefer it where image size matters and test it before relying on it, since it
is not the one the benchmark numbers describe.

### Using the Official Image

```bash
docker run -d \
  --name postrust \
  -p 3000:3000 \
  -e DATABASE_URL="postgres://user:pass@host:5432/db" \
  -e PGRST_DB_ANON_ROLE="web_anon" \
  -e PGRST_JWT_SECRET="your-secret-key" \
  postrust/postrust:5.1.0
```

### Building Your Own Image (with Custom Routes)

If you've written your own binary with [custom routes](./custom-routes.md), build an image of it. Here the crate is named `my-api`:

```dockerfile
# Dockerfile
FROM rust:1.94-bookworm AS builder

# Install build dependencies
RUN apt-get update && apt-get install -y pkg-config libssl-dev

WORKDIR /app

# Copy your crate
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release

# Runtime stage
FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y libssl3 ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/my-api /usr/local/bin/

# Default environment
ENV PGRST_SERVER_HOST=0.0.0.0
ENV PGRST_SERVER_PORT=3000
ENV PGRST_DB_POOL_SIZE=10

EXPOSE 3000

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:3000/_/health || exit 1

CMD ["my-api"]
```

Build and run:

```bash
# Build the image
docker build -t my-postrust:latest .

# Run with environment file
docker run -d \
  --name postrust \
  -p 3000:3000 \
  --env-file .env \
  my-postrust:latest

# Or with inline environment variables
docker run -d \
  --name postrust \
  -p 3000:3000 \
  -e DATABASE_URL="postgres://user:pass@host:5432/db" \
  -e PGRST_DB_ANON_ROLE="web_anon" \
  -e PGRST_JWT_SECRET="your-secret-key" \
  -e STRIPE_WEBHOOK_SECRET="whsec_..." \
  my-postrust:latest
```

### Multi-Architecture Build

Build for multiple platforms (useful for deploying to ARM64 servers like AWS Graviton):

```bash
# Create builder for multi-arch
docker buildx create --name mybuilder --use

# Build and push for amd64 and arm64
docker buildx build \
  --platform linux/amd64,linux/arm64 \
  -t your-registry/postrust:latest \
  --push .
```

### Docker Compose

```yaml
version: '3.8'

services:
  postgres:
    image: postgres:16-alpine
    environment:
      POSTGRES_PASSWORD: postgres
      POSTGRES_DB: app
    volumes:
      - postgres_data:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U postgres"]
      interval: 5s
      timeout: 5s
      retries: 5

  postrust:
    image: postrust/postrust:5.1.0
    depends_on:
      postgres:
        condition: service_healthy
    environment:
      DATABASE_URL: postgres://postgres:postgres@postgres:5432/app
      PGRST_DB_ANON_ROLE: web_anon
      PGRST_JWT_SECRET: ${JWT_SECRET}
    ports:
      - "3000:3000"

volumes:
  postgres_data:
```

## Standalone Server

Download a binary from the
[Releases page](https://github.com/postrust/postrust/releases), or
[build one](#building-from-source).

### Running with systemd

Create `/etc/systemd/system/postrust.service`:

```ini
[Unit]
Description=Postrust REST API Server
After=network.target postgresql.service

[Service]
Type=simple
User=postrust
Group=postrust
WorkingDirectory=/opt/postrust
ExecStart=/opt/postrust/postrust
Restart=always
RestartSec=5

# Core Environment
Environment=DATABASE_URL=postgres://user:pass@localhost:5432/mydb
Environment=PGRST_DB_ANON_ROLE=web_anon
Environment=PGRST_JWT_SECRET=your-secret-key
Environment=PGRST_LOG_LEVEL=info

# Custom Routes Environment (for webhooks, etc.)
Environment=STRIPE_WEBHOOK_SECRET=whsec_...
Environment=GITHUB_WEBHOOK_SECRET=...

# Security
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true

[Install]
WantedBy=multi-user.target
```

Enable and start:

```bash
sudo systemctl enable postrust
sudo systemctl start postrust
sudo systemctl status postrust
```

## AWS Lambda

The function serves what the server binary serves: the same router, built by
the same code. REST under `/api`, GraphQL at `/v1/graphql` (Hasura's contract,
Apollo Federation when `PGRST_GRAPHQL_FEDERATION` is set), `/healthz`, JWT
authentication, the role switch and the `request.jwt.claims` a row-level
security policy reads. Two things a Lambda cannot do are left out:

- **GraphQL subscriptions.** API Gateway and function URLs do not upgrade a
  connection to a WebSocket, so the schema has no `Subscription` root.
- **`PGRST_DB_CHANNEL_ENABLED`.** A sandbox is frozen between invocations, so a
  `LISTEN` for schema reloads would be asleep when the `NOTIFY` arrived. A new
  deployment, or a cold start, loads the schema afresh.

For the same reason `PGRST_DB_DIRECT_URI` is not connected to there: it is for
listening. It is checked for its form, and a plugin can use it.

The schema cache is loaded once per sandbox, in the init phase, so a warm
invocation does not pay for it and a database that cannot be reached fails the
init -- which Lambda reports and retries -- rather than every request.

`scripts/serverless/lambda.sh` builds the function and runs it in AWS's
`provided:al2023` image, against PostgreSQL with row-level security, and is
what CI runs on every change that could reach it.

> **Never connect the function as a superuser or a table owner.** Connect as
> a `NOINHERIT` `authenticator` role with no privileges of its own, granted the
> roles a token may name, exactly as for the server -- see
> [The Role Postrust Connects As](authentication.md#the-role-postrust-connects-as).
> Requests switch to the token's role, but loading the schema cache and
> reading GraphQL enum tables run as the login role, and a superuser does
> those with privileges that ignore grants and row-level security.

### Prerequisites

```bash
# Install cargo-lambda
cargo install cargo-lambda
```

### Building

```bash
# Build for Lambda
cargo lambda build --release -p postrust-lambda

# Output: target/lambda/postrust-lambda/bootstrap
```

### AWS SAM Deployment

`template.yaml`:

```yaml
AWSTemplateFormatVersion: '2010-09-09'
Transform: AWS::Serverless-2016-10-31

Parameters:
  DatabaseUrl:
    Type: String
    NoEcho: true
  JwtSecret:
    Type: String
    NoEcho: true

Resources:
  PostrustFunction:
    Type: AWS::Serverless::Function
    Properties:
      Handler: bootstrap
      Runtime: provided.al2023
      CodeUri: target/lambda/postrust-lambda/
      MemorySize: 256
      Timeout: 30
      Environment:
        Variables:
          DATABASE_URL: !Ref DatabaseUrl
          PGRST_DB_ANON_ROLE: web_anon
          PGRST_JWT_SECRET: !Ref JwtSecret
      VpcConfig:
        SecurityGroupIds:
          - !Ref LambdaSecurityGroup
        SubnetIds:
          - !Ref PrivateSubnet1
          - !Ref PrivateSubnet2
      Events:
        Api:
          Type: HttpApi
          Properties:
            Path: /{proxy+}
            Method: ANY

Outputs:
  ApiUrl:
    Value: !Sub "https://${ServerlessHttpApi}.execute-api.${AWS::Region}.amazonaws.com"
```

Deploy:

```bash
sam build
sam deploy --guided
```

### Serverless Framework

`serverless.yml`:

```yaml
service: postrust-api

provider:
  name: aws
  runtime: provided.al2023
  region: us-east-1
  memorySize: 256
  timeout: 30
  environment:
    DATABASE_URL: ${ssm:/postrust/database-url}
    PGRST_DB_ANON_ROLE: web_anon
    PGRST_JWT_SECRET: ${ssm:/postrust/jwt-secret}
  vpc:
    securityGroupIds:
      - sg-xxxxxxxxx
    subnetIds:
      - subnet-xxxxxxxx
      - subnet-yyyyyyyy

package:
  artifact: target/lambda/postrust-lambda/bootstrap.zip

functions:
  api:
    handler: bootstrap
    events:
      - httpApi:
          path: /{proxy+}
          method: ANY
```

Deploy:

```bash
serverless deploy
```

### Paths and stages

A function URL, and an HTTP API's `$default` stage, pass the path through
unchanged: `/api/todos` reaches the function as `/api/todos`. A named stage
prefixes it (`/prod/api/todos`); set `AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH=true`
to have it removed.

### Lambda Best Practices

1. **Connection Pooling**: two connections per sandbox unless
   `PGRST_DB_POOL_SIZE` says otherwise. A sandbox answers one invocation at a
   time, so the server's larger default would hold connections nothing uses --
   multiplied by every concurrent sandbox. Two rather than one because a
   GraphQL mutation holds its transaction while its resolvers read.

2. **VPC Configuration**: Place Lambda in the same VPC as RDS

3. **RDS Proxy**: Use RDS Proxy for connection pooling at scale

4. **Provisioned Concurrency**: Reduce cold starts for critical APIs

5. **Memory**: 256-512 MB is usually sufficient

## Kubernetes

### Deployment

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: postrust
spec:
  replicas: 3
  selector:
    matchLabels:
      app: postrust
  template:
    metadata:
      labels:
        app: postrust
    spec:
      containers:
      - name: postrust
        image: postrust/postrust:5.1.0
        ports:
        - containerPort: 3000
        env:
        - name: DATABASE_URL
          valueFrom:
            secretKeyRef:
              name: postrust-secrets
              key: database-url
        - name: PGRST_JWT_SECRET
          valueFrom:
            secretKeyRef:
              name: postrust-secrets
              key: jwt-secret
        - name: PGRST_DB_ANON_ROLE
          value: "web_anon"
        resources:
          requests:
            memory: "64Mi"
            cpu: "100m"
          limits:
            memory: "256Mi"
            cpu: "500m"
        livenessProbe:
          httpGet:
            path: /_/health
            port: 3000
          initialDelaySeconds: 5
          periodSeconds: 10
        readinessProbe:
          httpGet:
            path: /_/ready
            port: 3000
          initialDelaySeconds: 5
          periodSeconds: 5
```

### Service

```yaml
apiVersion: v1
kind: Service
metadata:
  name: postrust
spec:
  selector:
    app: postrust
  ports:
  - port: 80
    targetPort: 3000
  type: ClusterIP
```

### Ingress

```yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: postrust
  annotations:
    kubernetes.io/ingress.class: nginx
    cert-manager.io/cluster-issuer: letsencrypt-prod
spec:
  tls:
  - hosts:
    - api.example.com
    secretName: postrust-tls
  rules:
  - host: api.example.com
    http:
      paths:
      - path: /
        pathType: Prefix
        backend:
          service:
            name: postrust
            port:
              number: 80
```

### Helm Chart

The chart is not in a Helm repository. Install it from a clone of this one, where
it is `charts/postrust`. It creates a Deployment,
a Service and a Secret for the connection string, sets `PGRST_SERVER_HOST` so the
Service can reach the container, and points the readiness probe at `/_/ready`,
which checks the database rather than only the process. See
[its README](../charts/postrust/README.md) for the full list of values.

```bash
git clone https://github.com/postrust/postrust.git && cd postrust

# Install
helm install postrust ./charts/postrust \
  --set database.url="postgres://..." \
  --set auth.jwtSecret="..." \
  --set replicas=3

# Upgrade
helm upgrade postrust ./charts/postrust --reuse-values
```

## Cloudflare Workers

The REST API runs in a Worker, reaching PostgreSQL through Hyperdrive, with
the same request pipeline and the same per-request role and claims as the
server. GraphQL is not available there. Setup, configuration, the schema cache
in KV, measured costs and limits are in [workers.md](workers.md).

## Building from source

Rust 1.94 or later. The binary is `target/release/postrust`.

```bash
cargo build --release -p postrust-server --features admin-ui,otel
```

| Feature | Adds |
|---------|------|
| `admin-ui` | The admin dashboard, Swagger UI, Scalar and the GraphQL playground at `/admin` |
| `otel` | OpenTelemetry export, and Prometheus metrics on the admin port |
| `compat-key-order` | JSON keys in the order `select` gives them. See [Key ordering](configuration.md#key-ordering-a-build-time-choice) |

The published images have `admin-ui` and `otel`. REST and GraphQL need no feature.

If you have added [custom routes](./custom-routes.md) or
[plugins](./plugins.md), build your own binary crate instead, with the same
features on its `postrust-server` dependency.

## Reverse Proxy

### Nginx

```nginx
upstream postrust {
    server 127.0.0.1:3000;
    keepalive 32;
}

server {
    listen 443 ssl http2;
    server_name api.example.com;

    ssl_certificate /etc/ssl/certs/api.example.com.crt;
    ssl_certificate_key /etc/ssl/private/api.example.com.key;

    location / {
        proxy_pass http://postrust;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Connection "";

        # Timeouts
        proxy_connect_timeout 60s;
        proxy_send_timeout 60s;
        proxy_read_timeout 60s;
    }
}
```

### Caddy

```
api.example.com {
    reverse_proxy localhost:3000
}
```

## Monitoring

### Health Check Endpoint

```bash
curl http://localhost:3000/_/health   # is the process up
# {"status":"ok","version":"5.1.0"}

curl http://localhost:3000/_/ready    # can it also reach the database
# {"ready":true,"database":true}
```

Use the first for liveness and the second for readiness. With
`PGRST_ADMIN_SERVER_PORT` set, `/live` and `/ready` answer on that port too, so a
probe need not reach the API.

### Prometheus Metrics

With `PGRST_ADMIN_SERVER_PORT` set, the published images serve Prometheus
metrics at `/metrics` on the admin port -- request durations, the pool, the
token cache, schema reloads -- and never on the API port. Traces and metrics
can also be exported over OTLP. See [Observability](./observability.md).

### Tracing and logging

Every request runs in a span named `request`, whose fields follow
OpenTelemetry's HTTP server conventions:

| Field | Value |
|-------|-------|
| `http.request.method` | `GET`, `POST`, ... |
| `url.path` | The path asked for, without the query string |
| `http.route` | The route that matched, not the path: `/api/{*path}` for every REST resource, `/v1/graphql` for GraphQL. Unset when nothing matched |
| `http.response.status_code` | Recorded when the response is ready |
| `otel.kind` | `server` |
| `otel.status_code` | `ERROR` on a 5xx; unset otherwise |
| `request_id` | See below |
| `trace_id` | See below |

Every line logged while a request is served carries those fields, so an error
from deep in the query path says which request it belonged to. REST requests
open `auth`, `plan`, `db.query` and `render` spans beneath it, at debug. The
`db.query` span carries `db.system`, `db.operation.name` (`select`, `insert`,
`update`, `delete`, `call`) and `db.collection.name`; set
`PGRST_OTEL_DB_STATEMENT=true` to add the main statement as `db.query.text`.
The statement is parameterized, so most request values are not in it, but table,
column and function names are; [observability](observability.md) has the rest.

**Request id.** A client's `x-request-id` is used when it is one value of at
most 128 visible ASCII characters; otherwise the server makes a UUID. Either
way it is returned in the `x-request-id` response header.

**Trace context.** A W3C `traceparent` header puts the request in the
caller's trace; `tracestate` is carried with it. A request without one, or
with one that does not parse (including version `ff`), starts a new trace.

The trace id also reaches the database, as the transaction-local setting
`request.trace_id` beside `request.method` and `request.path`. A function can
read it with `current_setting('request.trace_id', true)`, and `auto_explain`
output or a slow statement in the PostgreSQL log can be tied back to the trace
of the request that sent it.

**One line per request**, with the status and `latency_ms`, is logged at
debug. At the default `info` it would be a line for every request, and the
failures worth seeing are already logged where they happen, with their cause.

**JSON.** `PGRST_LOG_FORMAT=json` writes one JSON object per line, for a log
shipper. Each object has the event's fields, the current span, and every span
above it with its fields:

```bash
PGRST_LOG_FORMAT=json
RUST_LOG=postrust=debug,sqlx=warn
```

```json
{"timestamp":"2026-10-29T20:12:51.791304Z","level":"DEBUG","fields":{"message":"request finished","status":200,"latency_ms":38.36},"target":"postrust_server::telemetry","span":{"http.request.method":"GET","http.response.status_code":200,"http.route":"/api/{*path}","otel.kind":"server","request_id":"26dfa785-7249-45e2-9045-86565c2ea840","trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","url.path":"/api/users","name":"request"},"spans":[...]}
```

The Lambda adapter serves the same router, so it gets the same spans, and
reads `PGRST_LOG_FORMAT` too. A Cloudflare Worker has the engine's spans but
no request span or subscriber of its own.

Built with the `otel` feature, as the published images are, the spans are
exported over OTLP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, with the
caller's trace id and the `trace_id` above as the exported trace's; see
[Observability](./observability.md). Otherwise they reach the log and nothing
else.

## Fly.io

Fly.io provides easy deployment for Rust applications with global distribution.

### fly.toml

```toml
app = "my-postrust-api"
primary_region = "iad"

[build]
  dockerfile = "Dockerfile"

[env]
  PGRST_SERVER_HOST = "0.0.0.0"
  PGRST_SERVER_PORT = "8080"
  PGRST_DB_ANON_ROLE = "web_anon"
  PGRST_DB_SCHEMAS = "public"

[http_service]
  internal_port = 8080
  force_https = true
  auto_stop_machines = true
  auto_start_machines = true
  min_machines_running = 1

  [http_service.concurrency]
    type = "requests"
    hard_limit = 250
    soft_limit = 200

[[services]]
  protocol = "tcp"
  internal_port = 8080

  [[services.ports]]
    port = 80
    handlers = ["http"]

  [[services.ports]]
    port = 443
    handlers = ["tls", "http"]

  [[services.http_checks]]
    interval = "10s"
    timeout = "2s"
    path = "/_/health"
```

### Deploy

```bash
# Install Fly CLI
curl -L https://fly.io/install.sh | sh

# Login
fly auth login

# Launch (first time)
fly launch

# Set secrets
fly secrets set DATABASE_URL="postgres://..."
fly secrets set PGRST_JWT_SECRET="..."
fly secrets set STRIPE_WEBHOOK_SECRET="whsec_..."

# Deploy
fly deploy

# Check logs
fly logs

# Scale
fly scale count 3
```

### Connect to Fly Postgres

```bash
# Create Fly Postgres cluster
fly postgres create --name my-postrust-db

# Attach to app
fly postgres attach my-postrust-db

# DATABASE_URL is automatically set
```

## Railway

Railway provides simple Git-based deployments.

### railway.json

```json
{
  "$schema": "https://railway.app/railway.schema.json",
  "build": {
    "builder": "DOCKERFILE",
    "dockerfilePath": "Dockerfile"
  },
  "deploy": {
    "startCommand": "postrust",
    "healthcheckPath": "/_/health",
    "healthcheckTimeout": 30,
    "restartPolicyType": "ON_FAILURE",
    "restartPolicyMaxRetries": 3
  }
}
```

### Deploy

```bash
# Install Railway CLI
npm install -g @railway/cli

# Login
railway login

# Initialize project
railway init

# Link to existing project (if any)
railway link

# Add environment variables
railway variables set DATABASE_URL="postgres://..."
railway variables set PGRST_JWT_SECRET="..."

# Deploy
railway up

# View logs
railway logs
```

### Railway with Postgres

```bash
# Add Postgres plugin
railway add -p postgresql

# Environment variable is automatically set
# DATABASE_URL=postgres://...
```

## Render

### render.yaml (Blueprint)

```yaml
services:
  - type: web
    name: postrust-api
    env: docker
    dockerfilePath: ./Dockerfile
    dockerContext: .
    healthCheckPath: /_/health
    envVars:
      - key: DATABASE_URL
        fromDatabase:
          name: postrust-db
          property: connectionString
      - key: PGRST_JWT_SECRET
        sync: false
      - key: PGRST_DB_ANON_ROLE
        value: web_anon
      - key: PGRST_SERVER_PORT
        value: 10000
      - key: STRIPE_WEBHOOK_SECRET
        sync: false
    autoDeploy: true

databases:
  - name: postrust-db
    databaseName: postrust
    user: postrust
    plan: starter
```

### Deploy

1. Push `render.yaml` to your repository
2. Go to Render Dashboard → Blueprints
3. Connect your repository
4. Deploy

## DigitalOcean App Platform

### app.yaml

```yaml
name: postrust-api
region: nyc
services:
  - name: api
    dockerfile_path: Dockerfile
    source_dir: /
    http_port: 3000
    instance_count: 1
    instance_size_slug: basic-xxs
    health_check:
      http_path: /_/health
    envs:
      - key: DATABASE_URL
        scope: RUN_TIME
        value: ${db.DATABASE_URL}
      - key: PGRST_JWT_SECRET
        scope: RUN_TIME
        type: SECRET
      - key: PGRST_DB_ANON_ROLE
        value: web_anon

databases:
  - name: db
    engine: PG
    version: "16"
    size: db-s-dev-database
```

### Deploy

```bash
# Install doctl
brew install doctl

# Authenticate
doctl auth init

# Create app from spec
doctl apps create --spec app.yaml

# Update app
doctl apps update <app-id> --spec app.yaml
```

## CI/CD Pipelines

### GitHub Actions

```yaml
# .github/workflows/deploy.yml
name: Deploy

on:
  push:
    branches: [main]

env:
  REGISTRY: ghcr.io
  IMAGE_NAME: ${{ github.repository }}

jobs:
  build-and-push:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      packages: write

    steps:
      - uses: actions/checkout@v4

      - name: Set up Docker Buildx
        uses: docker/setup-buildx-action@v3

      - name: Login to Container Registry
        uses: docker/login-action@v3
        with:
          registry: ${{ env.REGISTRY }}
          username: ${{ github.actor }}
          password: ${{ secrets.GITHUB_TOKEN }}

      - name: Build and push
        uses: docker/build-push-action@v5
        with:
          context: .
          push: true
          tags: ${{ env.REGISTRY }}/${{ env.IMAGE_NAME }}:latest
          cache-from: type=gha
          cache-to: type=gha,mode=max

  deploy:
    needs: build-and-push
    runs-on: ubuntu-latest
    steps:
      - name: Deploy to Fly.io
        uses: superfly/flyctl-actions/setup-flyctl@master
      - run: flyctl deploy --remote-only
        env:
          FLY_API_TOKEN: ${{ secrets.FLY_API_TOKEN }}
```

### GitLab CI

```yaml
# .gitlab-ci.yml
stages:
  - build
  - deploy

variables:
  DOCKER_IMAGE: $CI_REGISTRY_IMAGE:$CI_COMMIT_SHA

build:
  stage: build
  image: docker:24
  services:
    - docker:24-dind
  script:
    - docker login -u $CI_REGISTRY_USER -p $CI_REGISTRY_PASSWORD $CI_REGISTRY
    - docker build -t $DOCKER_IMAGE .
    - docker push $DOCKER_IMAGE
  only:
    - main

deploy:
  stage: deploy
  image: alpine:latest
  before_script:
    - apk add --no-cache curl
    - curl -L https://fly.io/install.sh | sh
  script:
    - flyctl deploy --image $DOCKER_IMAGE
  environment:
    name: production
  only:
    - main
```

## Production checklist

Before real traffic, work through the
[Production checklist](./production-checklist.md).
