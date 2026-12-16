output "vpc_origin_id" {
  description = "The VPC origin for your distribution's origin (vpc_origin_config.vpc_origin_id)"
  value       = aws_cloudfront_vpc_origin.gates.id
}

output "key_secret_arn" {
  description = "Put your Stilebase key in this secret"
  value       = local.key_secret_arn
}

output "origin_secret_arn" {
  description = "Your distribution's origin carries this secret as X-Stilebase-Origin (a custom header)"
  value       = aws_secretsmanager_secret.origin.arn
}

output "group_name" {
  description = "The gates' auto scaling group"
  value       = aws_autoscaling_group.gates.name
}

output "load_balancer_dns_name" {
  description = "The gates' load balancer: the domain of your distribution's origin for them (the attach script sets it)"
  value       = aws_lb.gates.dns_name
}

output "upstream_host" {
  description = "The Host the gates send your site (empty: the visitor's), for the attach script"
  value       = var.upstream_host
}

output "domain" {
  description = "Your site's domain as the gates know it (empty with a site key), for the attach script"
  value       = var.domain
}

output "upstream_headers_secret_arn" {
  description = "The secret of the headers the gates add for your site, for the attach script"
  value       = var.upstream_headers_secret_arn
}

output "upstream" {
  description = "Your site as the gates reach it, for the attach script"
  value       = var.upstream
}
