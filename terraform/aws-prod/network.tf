# VPC across var.az_count zones. Public subnets hold the ALB and NAT; everything else (tasks, RDS, RDS Proxy,
# EFS) is private.
resource "aws_vpc" "main" {
  cidr_block           = var.vpc_cidr
  enable_dns_support   = true
  enable_dns_hostnames = true
  tags                 = { Name = "${local.name}-vpc" }
}

resource "aws_internet_gateway" "igw" {
  vpc_id = aws_vpc.main.id
  tags   = { Name = "${local.name}-igw" }
}

resource "aws_subnet" "public" {
  count                   = var.az_count
  vpc_id                  = aws_vpc.main.id
  cidr_block              = cidrsubnet(var.vpc_cidr, 8, count.index)
  availability_zone       = local.azs[count.index]
  map_public_ip_on_launch = false
  tags                    = { Name = "${local.name}-public-${local.azs[count.index]}" }
}

resource "aws_subnet" "private" {
  count             = var.az_count
  vpc_id            = aws_vpc.main.id
  cidr_block        = cidrsubnet(var.vpc_cidr, 8, 100 + count.index)
  availability_zone = local.azs[count.index]
  tags              = { Name = "${local.name}-private-${local.azs[count.index]}" }
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.main.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.igw.id
  }
  tags = { Name = "${local.name}-public-rt" }
}

resource "aws_route_table_association" "public" {
  count          = var.az_count
  subnet_id      = aws_subnet.public[count.index].id
  route_table_id = aws_route_table.public.id
}

# Egress is needed for ECR pulls, Secrets Manager, CloudWatch Logs, freshclam signature updates and the AI
# provider APIs. S3 does not go through NAT; see the gateway endpoint below.
locals {
  nat_count = var.nat_gateway_per_az ? var.az_count : 1
}

resource "aws_eip" "nat" {
  count  = local.nat_count
  domain = "vpc"
  tags   = { Name = "${local.name}-nat-${count.index}" }
}

resource "aws_nat_gateway" "main" {
  count         = local.nat_count
  allocation_id = aws_eip.nat[count.index].id
  subnet_id     = aws_subnet.public[count.index].id
  tags          = { Name = "${local.name}-nat-${count.index}" }
  depends_on    = [aws_internet_gateway.igw]
}

resource "aws_route_table" "private" {
  count  = var.az_count
  vpc_id = aws_vpc.main.id
  route {
    cidr_block     = "0.0.0.0/0"
    nat_gateway_id = aws_nat_gateway.main[var.nat_gateway_per_az ? count.index : 0].id
  }
  tags = { Name = "${local.name}-private-rt-${count.index}" }
}

resource "aws_route_table_association" "private" {
  count          = var.az_count
  subnet_id      = aws_subnet.private[count.index].id
  route_table_id = aws_route_table.private[count.index].id
}

# Free, and keeps object traffic (the bulk of the bytes) off the NAT, which bills per GB.
resource "aws_vpc_endpoint" "s3" {
  vpc_id            = aws_vpc.main.id
  service_name      = "com.amazonaws.${var.region}.s3"
  vpc_endpoint_type = "Gateway"
  route_table_ids   = aws_route_table.private[*].id
  tags              = { Name = "${local.name}-s3" }
}

# ---------- security groups ----------
resource "aws_security_group" "alb" {
  name        = "${local.name}-alb"
  description = "Public ALB"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-alb" }
}

resource "aws_vpc_security_group_ingress_rule" "alb_http" {
  security_group_id = aws_security_group.alb.id
  description       = "HTTP, redirected to HTTPS by the listener"
  from_port         = 80
  to_port           = 80
  ip_protocol       = "tcp"
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_ingress_rule" "alb_https" {
  security_group_id = aws_security_group.alb.id
  description       = "HTTPS"
  from_port         = 443
  to_port           = 443
  ip_protocol       = "tcp"
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_egress_rule" "alb_to_app" {
  security_group_id            = aws_security_group.alb.id
  description                  = "To damd tasks"
  from_port                    = 8080
  to_port                      = 8080
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.damd.id
}

# One SG for every damd task (stateless and search owner) and one for workers, so rules read as roles.
resource "aws_security_group" "damd" {
  name        = "${local.name}-damd"
  description = "damd tasks"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-damd" }
}

resource "aws_vpc_security_group_ingress_rule" "damd_from_alb" {
  security_group_id            = aws_security_group.damd.id
  description                  = "API from the ALB"
  from_port                    = 8080
  to_port                      = 8080
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.alb.id
}

resource "aws_vpc_security_group_egress_rule" "damd_all" {
  security_group_id = aws_security_group.damd.id
  description       = "Egress: AWS APIs, AI providers, Postgres, clamd, EFS"
  ip_protocol       = "-1"
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_security_group" "worker" {
  name        = "${local.name}-worker"
  description = "dam-worker tasks (no inbound)"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-worker" }
}

resource "aws_vpc_security_group_egress_rule" "worker_all" {
  security_group_id = aws_security_group.worker.id
  description       = "Egress: AWS APIs, AI providers, Postgres, clamd, EFS"
  ip_protocol       = "-1"
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_security_group" "clamd" {
  name        = "${local.name}-clamd"
  description = "clamd"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-clamd" }
}

resource "aws_vpc_security_group_ingress_rule" "clamd_from_damd" {
  security_group_id            = aws_security_group.clamd.id
  description                  = "clamd from damd"
  from_port                    = 3310
  to_port                      = 3310
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.damd.id
}

resource "aws_vpc_security_group_ingress_rule" "clamd_from_worker" {
  security_group_id            = aws_security_group.clamd.id
  description                  = "clamd from workers"
  from_port                    = 3310
  to_port                      = 3310
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.worker.id
}

resource "aws_vpc_security_group_egress_rule" "clamd_all" {
  security_group_id = aws_security_group.clamd.id
  description       = "freshclam signature updates"
  ip_protocol       = "-1"
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_security_group" "efs" {
  name        = "${local.name}-efs"
  description = "Search index EFS"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-efs" }
}

resource "aws_vpc_security_group_ingress_rule" "efs_from_damd" {
  security_group_id            = aws_security_group.efs.id
  description                  = "NFS from damd (search owner)"
  from_port                    = 2049
  to_port                      = 2049
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.damd.id
}

resource "aws_vpc_security_group_ingress_rule" "efs_from_worker" {
  security_group_id            = aws_security_group.efs.id
  description                  = "NFS from workers"
  from_port                    = 2049
  to_port                      = 2049
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.worker.id
}

resource "aws_security_group" "proxy" {
  name        = "${local.name}-rds-proxy"
  description = "RDS Proxy"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-rds-proxy" }
}

resource "aws_vpc_security_group_ingress_rule" "proxy_from_damd" {
  security_group_id            = aws_security_group.proxy.id
  description                  = "Postgres from damd"
  from_port                    = 5432
  to_port                      = 5432
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.damd.id
}

resource "aws_vpc_security_group_ingress_rule" "proxy_from_worker" {
  security_group_id            = aws_security_group.proxy.id
  description                  = "Postgres from workers"
  from_port                    = 5432
  to_port                      = 5432
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.worker.id
}

resource "aws_vpc_security_group_egress_rule" "proxy_to_db" {
  security_group_id            = aws_security_group.proxy.id
  description                  = "To RDS"
  from_port                    = 5432
  to_port                      = 5432
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.db.id
}

resource "aws_security_group" "db" {
  name        = "${local.name}-db"
  description = "Postgres: from the proxy, and directly from tasks for migrations"
  vpc_id      = aws_vpc.main.id
  tags        = { Name = "${local.name}-db" }
}

resource "aws_vpc_security_group_ingress_rule" "db_from_proxy" {
  security_group_id            = aws_security_group.db.id
  description                  = "From RDS Proxy"
  from_port                    = 5432
  to_port                      = 5432
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.proxy.id
}

# `damctl migrate` bypasses the proxy (DDL, advisory locks, extension creation want a real session), so the
# worker SG, which the migrate task runs under, may reach the instance directly.
resource "aws_vpc_security_group_ingress_rule" "db_from_worker_direct" {
  security_group_id            = aws_security_group.db.id
  description                  = "Direct, for the one-off migrate task"
  from_port                    = 5432
  to_port                      = 5432
  ip_protocol                  = "tcp"
  referenced_security_group_id = aws_security_group.worker.id
}
