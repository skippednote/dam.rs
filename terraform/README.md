# Terraform

| Stack | What it is |
|---|---|
| `aws-dev/` | The single-host dev deployment: one EC2 instance, single-AZ RDS, S3, KMS, ECR. |
| `aws-prod/` | The Phase 1 production shape (ECS Fargate, ALB + WAF, Multi-AZ RDS + Proxy, EFS index). Validated only, never applied. Read its README first. |
| `nightly-ci/` | The IAM identity the nightly S3/Glacier conformance run uses. |

Apply is by hand; CI only checks `fmt` and `validate`. Nothing here is applied automatically.

## State

Both stacks use an S3 backend with S3-native locking (`use_lockfile`, Terraform 1.10 or later), so no
DynamoDB table is needed. The backend is a *partial* configuration: the bucket, key and region name one
account and are not committed.

1. Once per account, create a private, versioned, encrypted bucket for state. It is not managed by these
   stacks: state cannot live in a bucket the same state creates.
2. Per stack: `cp ../backend.hcl.example backend.hcl`, fill in the bucket, and give each stack its own `key`.
3. `terraform init -backend-config=backend.hcl`

If a stack already has local state, `terraform init -migrate-state -backend-config=backend.hcl` copies it
up. Do that before the next apply, not after.

## Providers

Every stack pins `hashicorp/aws ~> 6.0`, and `.terraform.lock.hcl` is committed for each stack with hashes
for darwin_arm64, linux_amd64 and linux_arm64. To move a provider forward:

```sh
terraform init -backend=false -upgrade
terraform providers lock -platform=darwin_arm64 -platform=linux_amd64 -platform=linux_arm64
```

## Checks

```sh
terraform fmt -check -recursive terraform
cd terraform/<stack> && terraform init -backend=false && terraform validate
```
