resource "aws_ecs_cluster" "main" {
  name = local.name
  setting {
    name  = "containerInsights"
    value = "enabled" # also what the worker's queue-depth autoscaling reads RunningTaskCount from
  }
}

resource "aws_cloudwatch_log_group" "svc" {
  for_each          = toset(["damd", "search-owner", "worker", "clamd", "migrate"])
  name              = "${local.log_group_prefix}/${each.key}"
  retention_in_days = var.log_retention_days
  kms_key_id        = aws_kms_key.main.arn
}

# clamd is found by DNS, not by an ALB: damd and workers dial it on :3310 over a private A record.
resource "aws_service_discovery_private_dns_namespace" "main" {
  name = "${local.name}.internal"
  vpc  = aws_vpc.main.id
}

resource "aws_service_discovery_service" "clamd" {
  name = "clamd"
  dns_config {
    namespace_id = aws_service_discovery_private_dns_namespace.main.id
    dns_records {
      ttl  = 10
      type = "A"
    }
    routing_policy = "MULTIVALUE"
  }
  health_check_custom_config {}
}

locals {
  index_mount = "/home/damrs/data/search"

  # Names are DAMRS_* exactly as crates/dam-core/src/config.rs reads them (`__` separates sections; unknown
  # keys are a startup failure, so a typo here is a crash loop, not a silent default).
  common_env = {
    DAMRS_ENVIRONMENT                = "production"
    DAMRS_SERVER__HOST               = "0.0.0.0"
    DAMRS_SERVER__PORT               = "8080"
    DAMRS_SERVER__PUBLIC_URL         = "https://${local.fqdn}"
    DAMRS_SERVER__ALLOWED_ORIGINS    = jsonencode(var.allowed_origins)
    DAMRS_SERVER__TRUSTED_PROXY_HOPS = "1" # the ALB; makes the public-route limiter key on the real client
    DAMRS_DATABASE__MAX_CONNECTIONS  = tostring(var.db_max_connections_per_task)
    DAMRS_DATABASE__MIN_CONNECTIONS  = "2"
    DAMRS_STORAGE__REGION            = var.region
    DAMRS_STORAGE__BUCKET            = local.bucket_name
    DAMRS_STORAGE__SSE_KMS_KEY_ID    = local.objects_kms
    DAMRS_SECURITY__CLAMD_ADDRESS    = "clamd.${aws_service_discovery_private_dns_namespace.main.name}:3310"
    DAMRS_SEARCH__INDEX_ROOT         = local.index_mount
    DAMRS_AI__SEALING_KEY_ID         = "v1"
    DAMRS_TELEMETRY__LOG_FORMAT      = "json"
    AWS_REGION                       = var.region
  }

  common_secrets = {
    DAMRS_DATABASE__URL           = aws_secretsmanager_secret.database_url.arn
    DAMRS_SERVER__URL_SIGNING_KEY = aws_secretsmanager_secret.app["url_signing_key"].arn
    DAMRS_AI__SEALING_KEY         = aws_secretsmanager_secret.app["sealing_key"].arn
  }

  env_list     = [for k, v in local.common_env : { name = k, value = v }]
  secrets_list = [for k, v in local.common_secrets : { name = k, valueFrom = v }]

  efs_volume = { name = "search-index" }
}

# ---------- damd, stateless (everything except the index routes) ----------
resource "aws_ecs_task_definition" "damd" {
  family                   = "${local.name}-damd"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = var.damd_cpu
  memory                   = var.damd_memory
  execution_role_arn       = aws_iam_role.execution.arn
  task_role_arn            = aws_iam_role.task.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = var.app_cpu_architecture
  }
  container_definitions = jsonencode([{
    name         = "damd"
    image        = var.app_image
    command      = ["damd"]
    essential    = true
    portMappings = [{ containerPort = 8080, protocol = "tcp" }]
    environment  = local.env_list
    secrets = concat(local.secrets_list, [
      { name = "DAMRS_SERVER__METRICS_TOKEN", valueFrom = aws_secretsmanager_secret.app["metrics_token"].arn },
    ])
    stopTimeout = 30
    logConfiguration = {
      logDriver = "awslogs"
      options = {
        awslogs-group         = aws_cloudwatch_log_group.svc["damd"].name
        awslogs-region        = var.region
        awslogs-stream-prefix = "damd"
      }
    }
  }])
}

resource "aws_ecs_service" "damd" {
  name            = "damd"
  cluster         = aws_ecs_cluster.main.id
  task_definition = aws_ecs_task_definition.damd.arn
  desired_count   = var.damd_min_count
  launch_type     = "FARGATE"

  deployment_minimum_healthy_percent = 100
  deployment_maximum_percent         = 200
  health_check_grace_period_seconds  = 60
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }

  network_configuration {
    subnets         = aws_subnet.private[*].id
    security_groups = [aws_security_group.damd.id]
  }
  load_balancer {
    target_group_arn = aws_lb_target_group.damd.arn
    container_name   = "damd"
    container_port   = 8080
  }

  lifecycle { ignore_changes = [desired_count] } # owned by the autoscaler
  depends_on = [aws_lb_listener.https]
}

# ---------- search owner: damd with the shared index mounted ----------
resource "aws_ecs_task_definition" "search_owner" {
  family                   = "${local.name}-search-owner"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = var.damd_cpu
  memory                   = var.damd_memory
  execution_role_arn       = aws_iam_role.execution.arn
  task_role_arn            = aws_iam_role.task.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = var.app_cpu_architecture
  }
  volume {
    name = local.efs_volume.name
    efs_volume_configuration {
      file_system_id     = aws_efs_file_system.search.id
      transit_encryption = "ENABLED"
      authorization_config {
        access_point_id = aws_efs_access_point.search.id
        iam             = "ENABLED"
      }
    }
  }
  container_definitions = jsonencode([{
    name         = "damd"
    image        = var.app_image
    command      = ["damd"]
    essential    = true
    portMappings = [{ containerPort = 8080, protocol = "tcp" }]
    environment  = local.env_list
    secrets = concat(local.secrets_list, [
      { name = "DAMRS_SERVER__METRICS_TOKEN", valueFrom = aws_secretsmanager_secret.app["metrics_token"].arn },
    ])
    mountPoints = [{ sourceVolume = local.efs_volume.name, containerPath = local.index_mount, readOnly = false }]
    stopTimeout = 30
    logConfiguration = {
      logDriver = "awslogs"
      options = {
        awslogs-group         = aws_cloudwatch_log_group.svc["search-owner"].name
        awslogs-region        = var.region
        awslogs-stream-prefix = "damd"
      }
    }
  }])
}

resource "aws_ecs_service" "search_owner" {
  name            = "damd-search-owner"
  cluster         = aws_ecs_cluster.main.id
  task_definition = aws_ecs_task_definition.search_owner.arn
  desired_count   = var.search_owner_count
  launch_type     = "FARGATE"

  # One task, so a deploy briefly runs two readers on the same index; readers are safe to overlap. A failed
  # task takes /search, /browse and /mcp down until its replacement is healthy: this is the availability gap
  # README calls out, not an oversight.
  deployment_minimum_healthy_percent = 0
  deployment_maximum_percent         = 200
  health_check_grace_period_seconds  = 60
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }

  network_configuration {
    subnets         = aws_subnet.private[*].id
    security_groups = [aws_security_group.damd.id]
  }
  load_balancer {
    target_group_arn = aws_lb_target_group.search_owner.arn
    container_name   = "damd"
    container_port   = 8080
  }
  depends_on = [aws_lb_listener.https, aws_efs_mount_target.search]
}

# ---------- dam-worker ----------
resource "aws_ecs_task_definition" "worker" {
  family                   = "${local.name}-worker"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = var.worker_cpu
  memory                   = var.worker_memory
  execution_role_arn       = aws_iam_role.execution.arn
  task_role_arn            = aws_iam_role.task.arn
  ephemeral_storage {
    size_in_gib = var.worker_ephemeral_storage_gib
  }
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = var.app_cpu_architecture
  }
  volume {
    name = local.efs_volume.name
    efs_volume_configuration {
      file_system_id     = aws_efs_file_system.search.id
      transit_encryption = "ENABLED"
      authorization_config {
        access_point_id = aws_efs_access_point.search.id
        iam             = "ENABLED"
      }
    }
  }
  container_definitions = jsonencode([{
    name        = "dam-worker"
    image       = var.app_image
    command     = ["dam-worker"]
    essential   = true
    environment = local.env_list
    secrets     = local.secrets_list
    mountPoints = [{ sourceVolume = local.efs_volume.name, containerPath = local.index_mount, readOnly = false }]
    # The worker drains on SIGTERM; give it time to finish what it holds before ECS sends SIGKILL (max 120).
    stopTimeout = 120
    logConfiguration = {
      logDriver = "awslogs"
      options = {
        awslogs-group         = aws_cloudwatch_log_group.svc["worker"].name
        awslogs-region        = var.region
        awslogs-stream-prefix = "worker"
      }
    }
  }])
}

resource "aws_ecs_service" "worker" {
  name            = "dam-worker"
  cluster         = aws_ecs_cluster.main.id
  task_definition = aws_ecs_task_definition.worker.arn
  desired_count   = var.worker_min_count
  launch_type     = "FARGATE"

  deployment_minimum_healthy_percent = 100
  deployment_maximum_percent         = 200
  deployment_circuit_breaker {
    enable   = true
    rollback = true
  }

  network_configuration {
    subnets         = aws_subnet.private[*].id
    security_groups = [aws_security_group.worker.id]
  }

  lifecycle { ignore_changes = [desired_count] }
  depends_on = [aws_efs_mount_target.search]
}

# ---------- clamd ----------
resource "aws_ecs_task_definition" "clamd" {
  family                   = "${local.name}-clamd"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = var.clamd_cpu
  memory                   = var.clamd_memory
  execution_role_arn       = aws_iam_role.execution.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = "X86_64"
  }
  container_definitions = jsonencode([{
    name         = "clamd"
    image        = var.clamd_image
    essential    = true
    portMappings = [{ containerPort = 3310, protocol = "tcp" }]
    # `clamdcheck.sh` ships in the official image. The long start period is the signature database loading.
    healthCheck = {
      command     = ["CMD-SHELL", "clamdcheck.sh"]
      interval    = 30
      timeout     = 10
      retries     = 3
      startPeriod = 300
    }
    logConfiguration = {
      logDriver = "awslogs"
      options = {
        awslogs-group         = aws_cloudwatch_log_group.svc["clamd"].name
        awslogs-region        = var.region
        awslogs-stream-prefix = "clamd"
      }
    }
  }])
}

resource "aws_ecs_service" "clamd" {
  name            = "clamd"
  cluster         = aws_ecs_cluster.main.id
  task_definition = aws_ecs_task_definition.clamd.arn
  desired_count   = var.clamd_count
  launch_type     = "FARGATE"

  deployment_minimum_healthy_percent = 100
  deployment_maximum_percent         = 200

  network_configuration {
    subnets         = aws_subnet.private[*].id
    security_groups = [aws_security_group.clamd.id]
  }
  service_registries {
    registry_arn = aws_service_discovery_service.clamd.arn
  }
}

# ---------- one-off: damctl migrate --all ----------
# Not a service. Run before rolling a new image (docker/DEPLOY.md order of operations):
#   aws ecs run-task --cluster <cluster> --launch-type FARGATE --task-definition <migrate family> \
#     --network-configuration "awsvpcConfiguration={subnets=[<private subnets>],securityGroups=[<worker sg>]}"
# It reads the DIRECT database URL, not the proxy: DDL, advisory locks and CREATE EXTENSION want a real session.
resource "aws_ecs_task_definition" "migrate" {
  family                   = "${local.name}-migrate"
  requires_compatibilities = ["FARGATE"]
  network_mode             = "awsvpc"
  cpu                      = 512
  memory                   = 1024
  execution_role_arn       = aws_iam_role.execution.arn
  task_role_arn            = aws_iam_role.task.arn
  runtime_platform {
    operating_system_family = "LINUX"
    cpu_architecture        = var.app_cpu_architecture
  }
  container_definitions = jsonencode([{
    name        = "migrate"
    image       = var.app_image
    command     = ["damctl", "migrate", "--all"]
    essential   = true
    environment = local.env_list
    secrets = [
      { name = "DAMRS_DATABASE__URL", valueFrom = aws_secretsmanager_secret.database_url_direct.arn },
      { name = "DAMRS_SERVER__URL_SIGNING_KEY", valueFrom = aws_secretsmanager_secret.app["url_signing_key"].arn },
      { name = "DAMRS_AI__SEALING_KEY", valueFrom = aws_secretsmanager_secret.app["sealing_key"].arn },
    ]
    logConfiguration = {
      logDriver = "awslogs"
      options = {
        awslogs-group         = aws_cloudwatch_log_group.svc["migrate"].name
        awslogs-region        = var.region
        awslogs-stream-prefix = "migrate"
      }
    }
  }])
}

# ---------- autoscaling ----------
resource "aws_appautoscaling_target" "damd" {
  service_namespace  = "ecs"
  scalable_dimension = "ecs:service:DesiredCount"
  resource_id        = "service/${aws_ecs_cluster.main.name}/${aws_ecs_service.damd.name}"
  min_capacity       = var.damd_min_count
  max_capacity       = var.damd_max_count
}

resource "aws_appautoscaling_policy" "damd_cpu" {
  name               = "${local.name}-damd-cpu"
  policy_type        = "TargetTrackingScaling"
  service_namespace  = aws_appautoscaling_target.damd.service_namespace
  scalable_dimension = aws_appautoscaling_target.damd.scalable_dimension
  resource_id        = aws_appautoscaling_target.damd.resource_id
  target_tracking_scaling_policy_configuration {
    target_value       = var.damd_cpu_target_percent
    scale_in_cooldown  = 300
    scale_out_cooldown = 60
    predefined_metric_specification {
      predefined_metric_type = "ECSServiceAverageCPUUtilization"
    }
  }
}

resource "aws_appautoscaling_policy" "damd_requests" {
  name               = "${local.name}-damd-requests"
  policy_type        = "TargetTrackingScaling"
  service_namespace  = aws_appautoscaling_target.damd.service_namespace
  scalable_dimension = aws_appautoscaling_target.damd.scalable_dimension
  resource_id        = aws_appautoscaling_target.damd.resource_id
  target_tracking_scaling_policy_configuration {
    target_value       = var.damd_requests_per_target
    scale_in_cooldown  = 300
    scale_out_cooldown = 60
    predefined_metric_specification {
      predefined_metric_type = "ALBRequestCountPerTarget"
      resource_label         = "${aws_lb.main.arn_suffix}/${aws_lb_target_group.damd.arn_suffix}"
    }
  }
}

resource "aws_appautoscaling_target" "worker" {
  service_namespace  = "ecs"
  scalable_dimension = "ecs:service:DesiredCount"
  resource_id        = "service/${aws_ecs_cluster.main.name}/${aws_ecs_service.worker.name}"
  min_capacity       = var.worker_min_count
  max_capacity       = var.worker_max_count
}

# Backlog per worker task = queued jobs / running tasks. THE QUEUED-JOBS METRIC IS NOT PUBLISHED BY ANYTHING IN
# THIS REPO. damd exposes `damrs_jobs{kind,state}` as Prometheus text at /metrics (bearer token), not as a
# CloudWatch metric. Until a publisher exists that sums state="queued" into
# <queue_metric_namespace>/QueuedJobs every minute, this policy sees no data and does nothing, which leaves the
# worker at worker_min_count: safe, but not autoscaling. README "Publishing the queue metric".
resource "aws_appautoscaling_policy" "worker_queue" {
  name               = "${local.name}-worker-queue-backlog"
  policy_type        = "TargetTrackingScaling"
  service_namespace  = aws_appautoscaling_target.worker.service_namespace
  scalable_dimension = aws_appautoscaling_target.worker.scalable_dimension
  resource_id        = aws_appautoscaling_target.worker.resource_id
  target_tracking_scaling_policy_configuration {
    target_value       = var.worker_queue_target_per_task
    scale_in_cooldown  = 600
    scale_out_cooldown = 60
    customized_metric_specification {
      metrics {
        id          = "queued"
        label       = "Queued jobs"
        return_data = false
        metric_stat {
          stat = "Average"
          metric {
            namespace   = var.queue_metric_namespace
            metric_name = "QueuedJobs"
          }
        }
      }
      metrics {
        id          = "running"
        label       = "Running worker tasks"
        return_data = false
        metric_stat {
          stat = "Average"
          metric {
            namespace   = "ECS/ContainerInsights"
            metric_name = "RunningTaskCount"
            dimensions {
              name  = "ClusterName"
              value = aws_ecs_cluster.main.name
            }
            dimensions {
              name  = "ServiceName"
              value = aws_ecs_service.worker.name
            }
          }
        }
      }
      metrics {
        id          = "backlog"
        label       = "Queued jobs per worker task"
        expression  = "IF(running > 0, queued / running, queued)"
        return_data = true
      }
    }
  }
}
