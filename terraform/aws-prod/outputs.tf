output "url" {
  value = "https://${local.fqdn}"
}

output "alb_dns_name" {
  value = aws_lb.main.dns_name
}

output "cluster_name" {
  value = aws_ecs_cluster.main.name
}

output "private_subnet_ids" {
  description = "For `aws ecs run-task` (the migrate task)."
  value       = aws_subnet.private[*].id
}

output "worker_security_group_id" {
  description = "Security group to run the migrate task under (it may reach the database directly)."
  value       = aws_security_group.worker.id
}

output "migrate_task_definition" {
  value = aws_ecs_task_definition.migrate.family
}

output "objects_bucket" {
  value = local.bucket_name
}

output "kms_key_arn" {
  value = aws_kms_key.main.arn
}

output "rds_endpoint" {
  value = aws_db_instance.main.address
}

output "rds_proxy_endpoint" {
  value = aws_db_proxy.main.endpoint
}

output "secrets_to_populate" {
  description = "Secrets Manager secrets that Terraform creates empty. Populate each before the first service start."
  value       = { for k, s in aws_secretsmanager_secret.app : local.secret_names[k] => s.name }
}

output "queue_metric" {
  description = "The CloudWatch metric the worker autoscaler reads. Must be published; see README."
  value       = "${var.queue_metric_namespace}/QueuedJobs"
}
