variable "region" {
  type    = string
  default = "ap-south-1"
}

variable "profile" {
  type    = string
  default = null
}

variable "name_prefix" {
  type    = string
  default = "damrs-prod"
}

# ---------- edge ----------
variable "route53_zone_name" {
  description = "Existing public Route 53 zone (no trailing dot). Used for ACM DNS validation and the alias record."
  type        = string
}

variable "subdomain" {
  description = "Host label for the API under the zone, e.g. `damrs` gives damrs.<zone>."
  type        = string
  default     = "damrs"
}

variable "waf_rate_limit_per_5min" {
  description = "Per-IP request ceiling over 5 minutes before the WAF blocks. Coarse backstop; the app has its own limiter on public routes."
  type        = number
  default     = 5000
}

variable "alb_deletion_protection" {
  type    = bool
  default = true
}

# ---------- network ----------
variable "vpc_cidr" {
  type    = string
  default = "10.30.0.0/16"
}

variable "az_count" {
  description = "Availability zones to span. Two is the floor for the ALB, RDS Multi-AZ and EFS."
  type        = number
  default     = 2
  validation {
    condition     = var.az_count >= 2 && var.az_count <= 3
    error_message = "az_count must be 2 or 3."
  }
}

variable "nat_gateway_per_az" {
  description = "One NAT gateway per AZ (resilient, ~$33/mo each) or a single shared one (cheaper; an AZ outage then takes out egress for the other AZ)."
  type        = bool
  default     = false
}

# ---------- images ----------
variable "app_image" {
  description = "Full image reference for damd, dam-worker and damctl (one image, three commands), e.g. <acct>.dkr.ecr.<region>.amazonaws.com/damrs:<sha>. Pin a tag or digest, never `latest`."
  type        = string
}

variable "ecr_repository_arn" {
  description = "ARN of the ECR repository holding app_image, so the task execution role can pull from it."
  type        = string
}

variable "app_cpu_architecture" {
  description = "Must match the architecture app_image was built for."
  type        = string
  default     = "ARM64"
  validation {
    condition     = contains(["ARM64", "X86_64"], var.app_cpu_architecture)
    error_message = "app_cpu_architecture must be ARM64 or X86_64."
  }
}

variable "clamd_image" {
  description = "ClamAV daemon image. The official clamav/clamav image has no arm64 build, so this service runs on X86_64. Mirror it into ECR for production: Docker Hub rate-limits anonymous pulls through a shared NAT address."
  type        = string
  default     = "clamav/clamav:1.4"
}

# ---------- damd ----------
variable "damd_min_count" {
  description = "Stateless damd tasks (everything except search/browse/mcp). The floor for availability."
  type        = number
  default     = 2
}

variable "damd_max_count" {
  type    = number
  default = 6
}

variable "damd_cpu" {
  type    = number
  default = 1024
}

variable "damd_memory" {
  type    = number
  default = 2048
}

variable "damd_cpu_target_percent" {
  type    = number
  default = 60
}

variable "damd_requests_per_target" {
  description = "ALBRequestCountPerTarget the stateless damd service scales on."
  type        = number
  default     = 1000
}

# ---------- search owner ----------
variable "search_owner_count" {
  description = "Tasks that serve /search*, /browse*, /mcp* from the shared EFS index. Keep 1 until the index tier is solved; see README. A second task is allowed by this variable, but untested."
  type        = number
  default     = 1
}

# ---------- worker ----------
variable "worker_min_count" {
  type    = number
  default = 1
}

variable "worker_max_count" {
  description = "Ceiling for queue-depth autoscaling. Default 1 (autoscaling configured, effectively off): more than one concurrent index writer over EFS is unverified. See README before raising."
  type        = number
  default     = 1
}

variable "worker_cpu" {
  type    = number
  default = 2048
}

variable "worker_memory" {
  description = "MiB. The worker buffers whole objects in RAM today (audit: performance finding on large originals), so size for the largest file you accept."
  type        = number
  default     = 8192
}

variable "worker_ephemeral_storage_gib" {
  type    = number
  default = 50
}

variable "worker_queue_target_per_task" {
  description = "Queued jobs per worker task the autoscaler tries to hold."
  type        = number
  default     = 500
}

variable "queue_metric_namespace" {
  description = "CloudWatch namespace the QueuedJobs metric must be published to. Nothing in this repo publishes it; see README."
  type        = string
  default     = "DamRs"
}

# ---------- clamd ----------
variable "clamd_count" {
  type    = number
  default = 1
}

variable "clamd_cpu" {
  type    = number
  default = 1024
}

variable "clamd_memory" {
  description = "MiB. clamd loads the full signature database into RAM (about 1.5 GB and growing)."
  type        = number
  default     = 4096
}

# ---------- database ----------
variable "db_instance_class" {
  type    = string
  default = "db.t4g.medium"
}

variable "db_allocated_storage" {
  type    = number
  default = 100
}

variable "db_max_allocated_storage" {
  description = "Storage autoscaling ceiling in GiB."
  type        = number
  default     = 500
}

variable "db_engine_version" {
  description = "Postgres 17 minor. pgvector, ltree and pgcrypto are all available on RDS PG17."
  type        = string
  default     = "17.6"
}

variable "db_backup_retention_days" {
  description = "PITR window. Point-in-time restore needs this above zero."
  type        = number
  default     = 14
}

variable "db_deletion_protection" {
  type    = bool
  default = true
}

variable "db_max_connections_per_task" {
  description = "DAMRS_DATABASE__MAX_CONNECTIONS for every damd/worker task. Total = this x task count; keep it under the instance's max_connections (about 400 on t4g.medium)."
  type        = number
  default     = 16
}

# ---------- object store ----------
variable "existing_bucket_name" {
  description = "Name of an existing objects bucket to reuse (for example the one aws-dev made). Empty creates a new bucket. See README for importing instead."
  type        = string
  default     = ""
}

variable "existing_kms_key_arn" {
  description = "CMK that bucket's objects are encrypted under. Required when existing_bucket_name is set; ignored otherwise."
  type        = string
  default     = ""
}

variable "allowed_origins" {
  description = "Browser origins allowed by DAMRS_SERVER__ALLOWED_ORIGINS. Empty in production means no cross-origin browser client can reach the API."
  type        = list(string)
  default     = []
}

variable "log_retention_days" {
  type    = number
  default = 30
}

variable "alarm_sns_topic_arn" {
  description = "SNS topic for alarms. Empty creates the alarms without an action."
  type        = string
  default     = ""
}
