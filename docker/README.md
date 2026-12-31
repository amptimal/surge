# Surge dashboard container

`docker/Dockerfile` builds the runtime image used by both local
self-hosting and the public `dashboards.amptimal.com` deployment.

## Public-deploy environment variables

These are no-ops on local runs (defaults match dev behavior) and are
flipped on for the App Runner deployment behind CloudFront.

| Variable | Default | Effect |
|---|---|---|
| `SURGE_DASHBOARD_INCLUDE` | unset (mount all) | Comma-separated whitelist of dashboard names to mount. Set to `battery,datacenter` for the public deployment so GO C3 / RTO routes return 404 even though the code is shipped. |
| `SURGE_CF_SHARED_SECRET` | unset (no gate) | When set, the hub rejects any request that doesn't carry an `X-Cf-Secret` header equal to this value. CloudFront injects the header on every forwarded request; direct hits to the App Runner URL get 403. |
| `SURGE_DASHBOARD_PUBLIC_MODE` | `0` | Set to `1` on the datacenter dashboard to clamp `mip_rel_gap ≥ 0.01` and `mip_time_limit_secs ≤ 20` so abuse cases can't pin a worker for 2 minutes. |
| `SURGE_DASHBOARD_MAX_PERIODS_BATTERY` | `5000` | Hard server-side cap on `time_axis.periods` for `/battery/api/solve`. Returns 400 above. |
| `SURGE_DASHBOARD_MAX_PERIODS_DATACENTER` | `1500` | Same, for the datacenter dashboard. |
| `SURGE_DASHBOARD_MAX_CONCURRENT` | `16` | Per-dashboard semaphore depth. Excess requests get 503. |
| `SURGE_DASHBOARD_MIN_MIP_GAP` | `0.01` | Floor applied when `PUBLIC_MODE=1`. |
| `SURGE_DASHBOARD_MAX_MIP_TIME_SECS` | `20.0` | Ceiling applied when `PUBLIC_MODE=1`. |

Existing image-level env vars (`HIGHS_LIB_DIR`, `IPOPT_LIB_DIR`,
`SURGE_GO_C3_*`) keep their meaning — see the Dockerfile.

## Build & push

The image is published manually via the
[`Publish surge-dashboard image`](../.github/workflows/publish-dashboard-image.yml)
GitHub Action. Trigger it from the Actions tab when a new image is
needed; it builds `docker/Dockerfile` and pushes to ECR with both a
short-SHA tag and (optionally) `:latest`. App Runner auto-deploys when
`:latest` moves.

The action requires three GitHub repository variables:

- `AWS_DEPLOY_ROLE_ARN` — IAM role the GH OIDC token assumes
- `AWS_REGION` — e.g. `us-east-2`
- `ECR_REGISTRY` — e.g. `<account>.dkr.ecr.us-east-2.amazonaws.com`
- `ECR_REPOSITORY` — e.g. `surge-dashboard`

These are set up in the amptimal repo's Terraform (Phase 2).

## Local build

```bash
docker build -f docker/Dockerfile -t surge:latest .
docker run --rm -p 127.0.0.1:8787:8787 surge:latest
```

For the public-deploy configuration locally:

```bash
docker run --rm -p 127.0.0.1:8787:8787 \
  -e SURGE_DASHBOARD_INCLUDE=battery,datacenter \
  -e SURGE_DASHBOARD_PUBLIC_MODE=1 \
  -e SURGE_CF_SHARED_SECRET=test-secret \
  surge:latest

# Verify gating works
curl -sI http://127.0.0.1:8787/api/dashboards         # 403
curl -sI http://127.0.0.1:8787/api/dashboards \
  -H 'X-Cf-Secret: test-secret'                       # 200
```
