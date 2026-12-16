output "vpc_origin_id" {
  description = "The VPC origin for your distribution's origin (vpc_origin_config.vpc_origin_id)"
  value       = aws_cloudfront_vpc_origin.gates.id
}

output "key_secret_arn" {
  description = "Put your Stilebase key in this secret"
  value       = aws_secretsmanager_secret.key.arn
}

output "origin_secret_arn" {
  description = "Your distribution's origin carries this secret as X-Stilebase-Origin (a custom header)"
  value       = aws_secretsmanager_secret.origin.arn
}

output "group_name" {
  description = "The gates' auto scaling group"
  value       = aws_autoscaling_group.gates.name
}
