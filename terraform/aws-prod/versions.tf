terraform {
  required_version = ">= 1.10"
  required_providers {
    aws    = { source = "hashicorp/aws", version = "~> 6.0" }
    random = { source = "hashicorp/random", version = "~> 3.6" }
  }

  # Partial backend, same shape as the other stacks; see terraform/README.md. Use key
  # `dam.rs/aws-prod/terraform.tfstate`.
  backend "s3" {
    encrypt      = true
    use_lockfile = true
  }
}

provider "aws" {
  region  = var.region
  profile = var.profile
  default_tags {
    tags = {
      Project   = "dam.rs"
      Env       = "prod"
      ManagedBy = "terraform"
    }
  }
}

# CloudFront and WAF-for-CloudFront live in us-east-1; this stack uses a regional WAF and a regional ALB, so
# one provider is enough.

data "aws_caller_identity" "me" {}
data "aws_availability_zones" "available" { state = "available" }

locals {
  name = var.name_prefix
  azs  = slice(data.aws_availability_zones.available.names, 0, var.az_count)
  # The three route families that read the Tantivy index. See README "The search index is the blocker".
  search_owner_paths = ["/search*", "/browse*", "/mcp*"]
  log_group_prefix   = "/damrs/${local.name}"
  fqdn               = "${var.subdomain}.${var.route53_zone_name}"
}
