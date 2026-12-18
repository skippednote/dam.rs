# ---------- KMS ----------
# One CMK for S3 objects (when the bucket is created here), RDS, EFS, Secrets Manager and logs. Account root
# holds the key policy so IAM policies govern use (same pattern as aws-dev); CloudWatch Logs needs its own
# statement because it is a service principal, not an IAM principal in this account.
resource "aws_kms_key" "main" {
  description             = "${local.name} CMK"
  deletion_window_in_days = 30
  enable_key_rotation     = true
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid       = "AccountRoot"
        Effect    = "Allow"
        Principal = { AWS = "arn:aws:iam::${data.aws_caller_identity.me.account_id}:root" }
        Action    = "kms:*"
        Resource  = "*"
      },
      {
        Sid       = "CloudWatchLogs"
        Effect    = "Allow"
        Principal = { Service = "logs.${var.region}.amazonaws.com" }
        Action    = ["kms:Encrypt*", "kms:Decrypt*", "kms:ReEncrypt*", "kms:GenerateDataKey*", "kms:Describe*"]
        Resource  = "*"
        Condition = {
          ArnLike = {
            "kms:EncryptionContext:aws:logs:arn" = "arn:aws:logs:${var.region}:${data.aws_caller_identity.me.account_id}:log-group:${local.log_group_prefix}/*"
          }
        }
      },
    ]
  })
}

resource "aws_kms_alias" "main" {
  name          = "alias/${local.name}"
  target_key_id = aws_kms_key.main.key_id
}

# ---------- S3 objects bucket ----------
# Reuse vs create. To reuse the dev bucket's data in prod, set existing_bucket_name and existing_kms_key_arn:
# this stack then neither creates nor modifies the bucket, only grants the tasks access to it. To bring a bucket
# under this stack instead, `terraform import` it into aws_s3_bucket.objects[0] (and its sibling resources);
# README has the commands. A bucket created here starts empty.
locals {
  create_bucket  = var.existing_bucket_name == ""
  bucket_name    = local.create_bucket ? aws_s3_bucket.objects[0].bucket : var.existing_bucket_name
  bucket_arn     = "arn:aws:s3:::${local.bucket_name}"
  objects_kms    = local.create_bucket ? aws_kms_key.main.arn : var.existing_kms_key_arn
  inventory_path = "inventory/${local.bucket_name}/daily"
}

resource "random_id" "bucket" {
  count       = local.create_bucket ? 1 : 0
  byte_length = 4
}

resource "aws_s3_bucket" "objects" {
  count         = local.create_bucket ? 1 : 0
  bucket        = "${local.name}-objects-${random_id.bucket[0].hex}"
  force_destroy = false
  tags          = { Name = "${local.name}-objects" }
}

resource "aws_s3_bucket_versioning" "objects" {
  count  = local.create_bucket ? 1 : 0
  bucket = aws_s3_bucket.objects[0].id
  versioning_configuration { status = "Enabled" }
}

resource "aws_s3_bucket_public_access_block" "objects" {
  count                   = local.create_bucket ? 1 : 0
  bucket                  = aws_s3_bucket.objects[0].id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_server_side_encryption_configuration" "objects" {
  count  = local.create_bucket ? 1 : 0
  bucket = aws_s3_bucket.objects[0].id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm     = "aws:kms"
      kms_master_key_id = aws_kms_key.main.arn
    }
    bucket_key_enabled = true
  }
}

# Same lifecycle as aws-dev (DECISIONS.md 2026-09-30): current versions to Intelligent-Tiering, noncurrent
# versions expire after 30 days. Not S3 Inventory: add it alongside the bucket if the integrity scrub should
# read a manifest instead of HEADing every placement (DAMRS_STORAGE__INVENTORY_PREFIX is left unset here, so the
# scrub falls back to per-object HEADs).
resource "aws_s3_bucket_lifecycle_configuration" "objects" {
  count  = local.create_bucket ? 1 : 0
  bucket = aws_s3_bucket.objects[0].id
  rule {
    id     = "intelligent-tiering"
    status = "Enabled"
    filter {}
    transition {
      days          = 0
      storage_class = "INTELLIGENT_TIERING"
    }
  }
  rule {
    id     = "expire-noncurrent-versions"
    status = "Enabled"
    filter {}
    noncurrent_version_expiration {
      noncurrent_days = 30
    }
  }
}

# docker/DEPLOY.md: setting SSE_KMS_KEY_ID covers writes the app makes; a presigned PUT is made by the browser,
# so the bucket must refuse an unencrypted one. Only enforced on a bucket this stack owns.
data "aws_iam_policy_document" "bucket" {
  count = local.create_bucket ? 1 : 0
  statement {
    sid       = "DenyUnencryptedWrites"
    effect    = "Deny"
    actions   = ["s3:PutObject"]
    resources = ["${aws_s3_bucket.objects[0].arn}/*"]
    principals {
      type        = "*"
      identifiers = ["*"]
    }
    condition {
      test     = "StringNotEquals"
      variable = "s3:x-amz-server-side-encryption-aws-kms-key-id"
      values   = [aws_kms_key.main.arn]
    }
  }
  statement {
    sid       = "DenyInsecureTransport"
    effect    = "Deny"
    actions   = ["s3:*"]
    resources = [aws_s3_bucket.objects[0].arn, "${aws_s3_bucket.objects[0].arn}/*"]
    principals {
      type        = "*"
      identifiers = ["*"]
    }
    condition {
      test     = "Bool"
      variable = "aws:SecureTransport"
      values   = ["false"]
    }
  }
}

resource "aws_s3_bucket_policy" "objects" {
  count  = local.create_bucket ? 1 : 0
  bucket = aws_s3_bucket.objects[0].id
  policy = data.aws_iam_policy_document.bucket[0].json
}

# ---------- secrets ----------
# The database password is generated here (it has to exist before RDS does, and the proxy needs it in a secret),
# so it is in Terraform state; the state bucket is encrypted and private. Every other secret is a container
# only: Terraform never sees the value. Populate them once, out of band, before the first service start:
#   aws secretsmanager put-secret-value --secret-id <name> --secret-string "$(openssl rand -base64 48)"
# Services fail to start until each has a value, which is the intended failure (config validate() refuses the
# development placeholders in production).
resource "random_password" "db" {
  length  = 32
  special = false # lands in a URL
}

locals {
  secret_names = {
    url_signing_key = "DAMRS_SERVER__URL_SIGNING_KEY"
    sealing_key     = "DAMRS_AI__SEALING_KEY"
    metrics_token   = "DAMRS_SERVER__METRICS_TOKEN"
  }
}

resource "aws_secretsmanager_secret" "app" {
  for_each                = local.secret_names
  name                    = "damrs/${local.name}/${each.value}"
  description             = "Value for ${each.value}. Populate out of band; not managed by Terraform."
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = 30
}

resource "aws_secretsmanager_secret" "db_credentials" {
  name                    = "damrs/${local.name}/db-credentials"
  description             = "{username,password} for RDS Proxy authentication."
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = 30
}

resource "aws_secretsmanager_secret_version" "db_credentials" {
  secret_id     = aws_secretsmanager_secret.db_credentials.id
  secret_string = jsonencode({ username = "damrs", password = random_password.db.result })
}

resource "aws_secretsmanager_secret" "database_url" {
  name                    = "damrs/${local.name}/DAMRS_DATABASE__URL"
  description             = "Postgres URL through RDS Proxy, for damd and dam-worker."
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = 30
}

resource "aws_secretsmanager_secret_version" "database_url" {
  secret_id     = aws_secretsmanager_secret.database_url.id
  secret_string = "postgres://damrs:${random_password.db.result}@${aws_db_proxy.main.endpoint}:5432/damrs?sslmode=require"
}

resource "aws_secretsmanager_secret" "database_url_direct" {
  name                    = "damrs/${local.name}/DAMRS_DATABASE__URL_DIRECT"
  description             = "Postgres URL straight to the instance, for the one-off migrate task only."
  kms_key_id              = aws_kms_key.main.arn
  recovery_window_in_days = 30
}

resource "aws_secretsmanager_secret_version" "database_url_direct" {
  secret_id     = aws_secretsmanager_secret.database_url_direct.id
  secret_string = "postgres://damrs:${random_password.db.result}@${aws_db_instance.main.address}:5432/damrs?sslmode=require"
}
