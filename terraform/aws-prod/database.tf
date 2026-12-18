# ---------- RDS PostgreSQL 17, Multi-AZ, PITR, behind RDS Proxy ----------
# Extensions: the app creates `vector` (pgvector), `ltree` and `pgcrypto` itself in schema `extensions` during
# `damctl migrate` (bins/damctl/src/main.rs, migrations/global/0001_control_plane.sql). All three are supported
# on RDS PG17 and none needs a parameter-group change or shared_preload_libraries entry. The migrating role must
# be allowed to CREATE EXTENSION: the RDS master user (damrs here) is a member of rds_superuser, which is.
resource "aws_db_subnet_group" "main" {
  name       = "${local.name}-db"
  subnet_ids = aws_subnet.private[*].id
  tags       = { Name = "${local.name}-db" }
}

resource "aws_db_parameter_group" "main" {
  name   = "${local.name}-pg17"
  family = "postgres17"

  # Fail a stuck statement instead of queueing every tenant behind it (audit: no lock_timeout anywhere). Set
  # per database rather than in app code, so it also covers `damctl migrate`. Raise statement_timeout in the
  # migrate session if a data rewrite legitimately needs longer.
  parameter {
    name  = "idle_in_transaction_session_timeout"
    value = "60000"
  }
  parameter {
    name         = "log_min_duration_statement"
    value        = "1000"
    apply_method = "immediate"
  }
}

resource "aws_db_instance" "main" {
  identifier     = "${local.name}-pg"
  engine         = "postgres"
  engine_version = var.db_engine_version
  instance_class = var.db_instance_class

  allocated_storage     = var.db_allocated_storage
  max_allocated_storage = var.db_max_allocated_storage
  storage_type          = "gp3"
  storage_encrypted     = true
  kms_key_id            = aws_kms_key.main.arn

  db_name  = "damrs"
  username = "damrs"
  password = random_password.db.result

  multi_az               = true
  db_subnet_group_name   = aws_db_subnet_group.main.name
  vpc_security_group_ids = [aws_security_group.db.id]
  parameter_group_name   = aws_db_parameter_group.main.name
  publicly_accessible    = false

  # PITR is automated backups with a retention above zero.
  backup_retention_period   = var.db_backup_retention_days
  backup_window             = "21:00-22:00" # UTC, early morning IST
  maintenance_window        = "sun:22:30-sun:23:30"
  copy_tags_to_snapshot     = true
  deletion_protection       = var.db_deletion_protection
  skip_final_snapshot       = false
  final_snapshot_identifier = "${local.name}-pg-final"

  auto_minor_version_upgrade            = true
  performance_insights_enabled          = true
  performance_insights_kms_key_id       = aws_kms_key.main.arn
  enabled_cloudwatch_logs_exports       = ["postgresql", "upgrade"]
  apply_immediately                     = false
  performance_insights_retention_period = 7

  tags = { Name = "${local.name}-pg" }
}

# ---------- RDS Proxy ----------
# What the proxy buys here is fast failover on Multi-AZ promotion (it holds client connections across the
# switch) and a ceiling on database connections as tasks scale out. What it does NOT buy, today: connection
# multiplexing. sqlx uses named prepared statements, and RDS Proxy pins a client connection to a backend for as
# long as the session has one, so expect pinned connections ~= client connections. Check the
# DatabaseConnectionsCurrentlySessionPinned metric before relying on the proxy to absorb a task-count spike;
# size DAMRS_DATABASE__MAX_CONNECTIONS x tasks against the instance's max_connections regardless.
resource "aws_iam_role" "proxy" {
  name = "${local.name}-rds-proxy"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "rds.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

data "aws_iam_policy_document" "proxy" {
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = [aws_secretsmanager_secret.db_credentials.arn]
  }
  statement {
    actions   = ["kms:Decrypt"]
    resources = [aws_kms_key.main.arn]
  }
}

resource "aws_iam_role_policy" "proxy" {
  name   = "read-db-credentials"
  role   = aws_iam_role.proxy.id
  policy = data.aws_iam_policy_document.proxy.json
}

resource "aws_db_proxy" "main" {
  name                   = "${local.name}-proxy"
  engine_family          = "POSTGRESQL"
  role_arn               = aws_iam_role.proxy.arn
  vpc_subnet_ids         = aws_subnet.private[*].id
  vpc_security_group_ids = [aws_security_group.proxy.id]
  require_tls            = true
  idle_client_timeout    = 1800

  auth {
    auth_scheme = "SECRETS"
    iam_auth    = "DISABLED"
    secret_arn  = aws_secretsmanager_secret.db_credentials.arn
  }

  depends_on = [aws_iam_role_policy.proxy, aws_secretsmanager_secret_version.db_credentials]
}

resource "aws_db_proxy_default_target_group" "main" {
  db_proxy_name = aws_db_proxy.main.name
  connection_pool_config {
    max_connections_percent      = 90
    max_idle_connections_percent = 50
    connection_borrow_timeout    = 30
  }
}

resource "aws_db_proxy_target" "main" {
  db_proxy_name          = aws_db_proxy.main.name
  target_group_name      = aws_db_proxy_default_target_group.main.name
  db_instance_identifier = aws_db_instance.main.identifier
}

# ---------- EFS: the shared Tantivy index (interim) ----------
resource "aws_efs_file_system" "search" {
  creation_token   = "${local.name}-search"
  encrypted        = true
  kms_key_id       = aws_kms_key.main.arn
  throughput_mode  = "elastic"
  performance_mode = "generalPurpose"
  tags             = { Name = "${local.name}-search" }
  lifecycle_policy {
    transition_to_ia = "AFTER_30_DAYS"
  }
}

resource "aws_efs_mount_target" "search" {
  count           = var.az_count
  file_system_id  = aws_efs_file_system.search.id
  subnet_id       = aws_subnet.private[count.index].id
  security_groups = [aws_security_group.efs.id]
}

# uid/gid 10001 is the `damrs` user in the Dockerfile.
resource "aws_efs_access_point" "search" {
  file_system_id = aws_efs_file_system.search.id
  posix_user {
    uid = 10001
    gid = 10001
  }
  root_directory {
    path = "/search"
    creation_info {
      owner_uid   = 10001
      owner_gid   = 10001
      permissions = "0755"
    }
  }
  tags = { Name = "${local.name}-search" }
}

resource "aws_efs_backup_policy" "search" {
  file_system_id = aws_efs_file_system.search.id
  backup_policy { status = "ENABLED" }
}
