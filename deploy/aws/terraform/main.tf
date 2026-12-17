# The AWS install of the Stilebase gate (deploy/aws/README.md): the same resources as the CloudFormation template
# (deploy/aws/cloudformation/gate.yaml), for owners who manage their distribution in Terraform.

data "aws_region" "current" {}
data "aws_partition" "current" {}

data "aws_vpc" "gates" {
  id = var.vpc_id
}

data "aws_ssm_parameter" "image" {
  count = var.image_id == "" ? 1 : 0
  name  = "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64"
}

locals {
  # the module's own release: its instance script is checked against the module's copy, so the two go together
  # (upgrade by taking the module at the new release's tag)
  gate_version = "0.2.0-rc.2"
  namespace    = "Stilebase/Gate"
  image_id     = var.image_id != "" ? var.image_id : nonsensitive(data.aws_ssm_parameter.image[0].value)
  # each secret by its full ARN: the gates may read those only
  secrets = compact([local.key_secret_arn, aws_secretsmanager_secret.origin.arn, var.upstream_headers_secret_arn])
  # every range of the VPC (subnets may be in a secondary one): the load balancer reaches the gates in them
  vpc_cidrs      = [for association in data.aws_vpc.gates.cidr_block_associations : association.cidr_block]
  key_secret_arn = var.key_secret_arn != "" ? var.key_secret_arn : aws_secretsmanager_secret.key[0].arn
  # the group's name is fixed, so the alarms (which name it) and its own instance refresh (which names them) meet
  group = "${var.name}-gates"
}

# The owner's key, outside Terraform once put in. A new secret (a renamed install, a replacement) starts blank, and the
# gates then pass every request until the key is put back in it: a secret the owner made (key_secret_arn) never is.
resource "aws_secretsmanager_secret" "key" {
  count       = var.key_secret_arn == "" ? 1 : 0
  name_prefix = "${var.name}-key-"
  description = "The Stilebase key of the gates of ${var.name}: put yours in it"
  tags        = var.tags
}

# blank until the owner puts their key in (a blank secret reads as no key: every request passes); never changed back
resource "aws_secretsmanager_secret_version" "key" {
  count         = var.key_secret_arn == "" ? 1 : 0
  secret_id     = aws_secretsmanager_secret.key[0].id
  secret_string = " "
  lifecycle {
    ignore_changes = [secret_string]
  }
}

resource "aws_secretsmanager_secret" "origin" {
  name_prefix = "${var.name}-origin-"
  description = "The secret CloudFront sends the gates of ${var.name} (X-Stilebase-Origin)"
  tags        = var.tags
}

data "aws_secretsmanager_random_password" "origin" {
  password_length     = 64
  exclude_punctuation = true
}

resource "aws_secretsmanager_secret_version" "origin" {
  secret_id     = aws_secretsmanager_secret.origin.id
  secret_string = data.aws_secretsmanager_random_password.origin.random_password
  lifecycle {
    ignore_changes = [secret_string]
  }
}

resource "aws_security_group" "load_balancer" {
  name_prefix = "${var.name}-lb-"
  description = "Stilebase gates load balancer - CloudFront VPC origin only"
  vpc_id      = var.vpc_id
  tags        = var.tags
  # its one way in: aws_vpc_security_group_ingress_rule.load_balancer_from_cloudfront
  egress {
    protocol    = "-1"
    from_port   = 0
    to_port     = 0
    cidr_blocks = local.vpc_cidrs
  }
  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_security_group" "gates" {
  name_prefix = "${var.name}-gates-"
  description = "Stilebase gates - their load balancer only (requests on 8080, health checks on 8081)"
  vpc_id      = var.vpc_id
  tags        = var.tags
  dynamic "ingress" {
    for_each = [8080, 8081]
    content {
      protocol        = "tcp"
      from_port       = ingress.value
      to_port         = ingress.value
      security_groups = [aws_security_group.load_balancer.id]
    }
  }
  egress {
    protocol    = "-1"
    from_port   = 0
    to_port     = 0
    cidr_blocks = ["0.0.0.0/0"]
  }
  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_lb" "gates" {
  name                             = "${var.name}-lb"
  load_balancer_type               = "network"
  internal                         = true
  subnets                          = var.subnet_ids
  security_groups                  = [aws_security_group.load_balancer.id]
  enable_cross_zone_load_balancing = true
  tags                             = var.tags
}

resource "aws_lb_target_group" "gates" {
  name_prefix = "gate-"
  protocol    = "TCP"
  port        = 8080
  vpc_id      = var.vpc_id
  target_type = "instance"
  # CloudFront's origin keep-alive (60 s) + the gate's drain (65 s) + its paid budget, and room
  deregistration_delay = 170
  # the gate trusts CloudFront by its origin secret, never by the address
  preserve_client_ip = false
  health_check {
    protocol            = "HTTP"
    port                = "8081"
    path                = "/healthz/ready"
    interval            = 10
    healthy_threshold   = 2
    unhealthy_threshold = 2
  }
  tags = var.tags
  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_lb_listener" "gates" {
  load_balancer_arn = aws_lb.gates.arn
  protocol          = "TCP"
  port              = 80
  default_action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.gates.arn
  }
}

resource "aws_cloudfront_vpc_origin" "gates" {
  vpc_origin_endpoint_config {
    name                   = "${var.name}-gates"
    arn                    = aws_lb.gates.arn
    http_port              = 80
    https_port             = 443
    origin_protocol_policy = "http-only"
    origin_ssl_protocols {
      items    = ["TLSv1.2"]
      quantity = 1
    }
  }
  tags       = var.tags
  depends_on = [aws_lb_listener.gates]
}

# CloudFront reaches a VPC origin from a security group of its own in the VPC (CloudFront-VPCOrigins-Service-SG), made
# with the VPC's first VPC origin: never from the VPC's address range. Read once the VPC origin exists.
data "aws_security_group" "cloudfront" {
  vpc_id     = var.vpc_id
  name       = "CloudFront-VPCOrigins-Service-SG"
  depends_on = [aws_cloudfront_vpc_origin.gates]
}

resource "aws_vpc_security_group_ingress_rule" "load_balancer_from_cloudfront" {
  security_group_id            = aws_security_group.load_balancer.id
  description                  = "CloudFront VPC origin (CloudFront-VPCOrigins-Service-SG)"
  ip_protocol                  = "tcp"
  from_port                    = 80
  to_port                      = 80
  referenced_security_group_id = data.aws_security_group.cloudfront.id
  tags                         = var.tags
}

resource "aws_iam_role" "gates" {
  name_prefix = "${var.name}-"
  tags        = var.tags
  assume_role_policy = jsonencode({
    Version   = "2012-10-17"
    Statement = [{ Effect = "Allow", Principal = { Service = "ec2.amazonaws.com" }, Action = "sts:AssumeRole" }]
  })
}

resource "aws_iam_role_policy" "gates" {
  name = "gate"
  role = aws_iam_role.gates.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = concat([
      { Effect = "Allow", Action = "secretsmanager:GetSecretValue", Resource = local.secrets },
      # Run Command (the attach script runs the install check through it), Session Manager, and State Manager, patching
      # and inventory where the account uses them: AmazonSSMManagedInstanceCore's actions without GetParameter(s),
      # which read every SSM parameter in the account.
      {
        Effect = "Allow"
        Action = [
          "ssm:UpdateInstanceInformation",
          "ssm:ListInstanceAssociations",
          "ssm:UpdateInstanceAssociationStatus",
          "ssm:DescribeAssociation",
          "ssm:GetDeployablePatchSnapshotForInstance",
          "ssm:GetDocument",
          "ssm:DescribeDocument",
          "ssm:GetManifest",
          "ssm:ListAssociations",
          "ssm:PutInventory",
          "ssm:PutComplianceItems",
          "ssm:PutConfigurePackageResult",
          "ssm:UpdateAssociationStatus",
          "ec2messages:AcknowledgeMessage",
          "ec2messages:DeleteMessage",
          "ec2messages:FailMessage",
          "ec2messages:GetEndpoint",
          "ec2messages:GetMessages",
          "ec2messages:SendReply",
          "ssmmessages:CreateControlChannel",
          "ssmmessages:CreateDataChannel",
          "ssmmessages:OpenControlChannel",
          "ssmmessages:OpenDataChannel",
        ]
        Resource = "*"
      },
      {
        Effect = "Allow"
        Action = [
          "autoscaling:CompleteLifecycleAction",
          "autoscaling:RecordLifecycleActionHeartbeat",
          "autoscaling:SetInstanceHealth",
        ]
        Resource = "arn:${data.aws_partition.current.partition}:autoscaling:${data.aws_region.current.region}:*:autoScalingGroup:*:autoScalingGroupName/${local.group}"
      },
      {
        Effect   = "Allow"
        Action   = ["autoscaling:DescribeAutoScalingInstances", "autoscaling:DescribeAutoScalingGroups"]
        Resource = "*"
      },
      {
        Effect    = "Allow"
        Action    = "cloudwatch:PutMetricData"
        Resource  = "*"
        Condition = { StringEquals = { "cloudwatch:namespace" = local.namespace } }
      },
      ], length(var.secrets_kms_key_arns) == 0 ? [] : [{
        Effect    = "Allow"
        Action    = "kms:Decrypt"
        Resource  = var.secrets_kms_key_arns
        Condition = { StringEquals = { "kms:ViaService" = "secretsmanager.${data.aws_region.current.region}.amazonaws.com" } }
    }])
  })
}

resource "aws_iam_instance_profile" "gates" {
  name_prefix = "${var.name}-"
  role        = aws_iam_role.gates.name
  tags        = var.tags
}

resource "aws_launch_template" "gates" {
  name_prefix            = "${var.name}-"
  image_id               = local.image_id
  instance_type          = var.instance_type
  vpc_security_group_ids = [aws_security_group.gates.id]
  iam_instance_profile {
    arn = aws_iam_instance_profile.gates.arn
  }
  metadata_options {
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }
  user_data = base64encode(templatefile("${path.module}/user_data.sh.tftpl", {
    gate_version                = local.gate_version
    gate_sha256                 = var.gate_sha256
    region                      = data.aws_region.current.region
    namespace                   = local.namespace
    key_secret_arn              = local.key_secret_arn
    origin_secret_arn           = aws_secretsmanager_secret.origin.arn
    upstream                    = var.upstream
    upstream_host               = var.upstream_host
    upstream_tls_name           = var.upstream_tls_name
    upstream_headers_secret_arn = var.upstream_headers_secret_arn
    domain                      = var.domain
    api_url                     = var.api_url
    script_sha256               = filesha256("${path.module}/../instance/gate-instance.sh")
  }))
  tag_specifications {
    resource_type = "instance"
    tags          = merge(var.tags, { Name = "${var.name}-gate" })
  }
  tags = var.tags
}

resource "aws_autoscaling_group" "gates" {
  name                      = local.group
  min_size                  = var.min_size
  max_size                  = var.max_size
  vpc_zone_identifier       = var.subnet_ids
  target_group_arns         = [aws_lb_target_group.gates.arn]
  health_check_type         = "ELB"
  health_check_grace_period = 300
  default_instance_warmup   = 120
  wait_for_capacity_timeout = "15m"

  launch_template {
    id      = aws_launch_template.gates.id
    version = aws_launch_template.gates.latest_version
  }

  initial_lifecycle_hook {
    name                 = "gate-launch"
    lifecycle_transition = "autoscaling:EC2_INSTANCE_LAUNCHING"
    heartbeat_timeout    = 300
    default_result       = "ABANDON"
  }

  initial_lifecycle_hook {
    name                 = "gate-terminate"
    lifecycle_transition = "autoscaling:EC2_INSTANCE_TERMINATING"
    heartbeat_timeout    = 240
    default_result       = "CONTINUE"
  }

  # a new launch template (another release, another size) replaces the gates a few at a time, new ones first, and
  # rolls back when the alarms go off
  instance_refresh {
    strategy = "Rolling"
    # a third of the gates at a time (at least one), new ones first; each counted healthy only after 5 minutes, past
    # the load balancer's own registration and checks, before the old ones it replaces are drained
    preferences {
      min_healthy_percentage = 100
      max_healthy_percentage = 133
      instance_warmup        = 300
      auto_rollback          = true
      alarm_specification {
        # never the Undecided alarm: a Stilebase outage must not roll back a good release
        alarms = [aws_cloudwatch_metric_alarm.rollback["unhealthy"].alarm_name, aws_cloudwatch_metric_alarm.rollback["internal_failures"].alarm_name]
      }
    }
  }

  dynamic "tag" {
    for_each = var.tags
    content {
      key                 = tag.key
      value               = tag.value
      propagate_at_launch = false
    }
  }
}

resource "aws_autoscaling_policy" "cpu" {
  name                   = "${var.name}-cpu"
  autoscaling_group_name = aws_autoscaling_group.gates.name
  policy_type            = "TargetTrackingScaling"
  target_tracking_configuration {
    predefined_metric_specification {
      predefined_metric_type = "ASGAverageCPUUtilization"
    }
    target_value = 80
  }
}

# requests in flight, a share of each gate's ceiling (its memory): a gate waiting on a slow site reaches it with CPU to
# spare
resource "aws_autoscaling_policy" "load" {
  name                   = "${var.name}-load"
  autoscaling_group_name = aws_autoscaling_group.gates.name
  policy_type            = "TargetTrackingScaling"
  target_tracking_configuration {
    customized_metric_specification {
      namespace   = local.namespace
      metric_name = "Load"
      statistic   = "Average"
      unit        = "Percent"
      metric_dimension {
        name  = "AutoScalingGroupName"
        value = local.group
      }
    }
    target_value = 60
  }
}

locals {
  alarms = {
    unhealthy = {
      description = "Gates failing their load balancer's health check"
      namespace   = "AWS/NetworkELB"
      metric      = "UnHealthyHostCount"
      dimensions  = { LoadBalancer = aws_lb.gates.arn_suffix, TargetGroup = aws_lb_target_group.gates.arn_suffix }
      statistic   = "Maximum"
      periods     = 3
      datapoints  = 3
      threshold   = 0
    }
    internal_failures = {
      description = "Failures inside the gates' own code (a bad release), never the site's or Stilebase's"
      namespace   = local.namespace
      metric      = "InternalFailures"
      dimensions  = { AutoScalingGroupName = local.group }
      statistic   = "Sum"
      periods     = 5
      datapoints  = 2
      threshold   = 0
    }
    undecided = {
      description = "Requests Stilebase gave the gates no usable decision for (passed, or a payment's 503)"
      namespace   = local.namespace
      metric      = "Undecided"
      dimensions  = { AutoScalingGroupName = local.group }
      statistic   = "Sum"
      periods     = 5
      datapoints  = 3
      threshold   = 50
    }
  }
}

resource "aws_cloudwatch_metric_alarm" "rollback" {
  for_each            = local.alarms
  alarm_name          = "${var.name}-${replace(each.key, "_", "-")}"
  alarm_description   = each.value.description
  namespace           = each.value.namespace
  metric_name         = each.value.metric
  dimensions          = each.value.dimensions
  statistic           = each.value.statistic
  period              = 60
  evaluation_periods  = each.value.periods
  datapoints_to_alarm = each.value.datapoints
  threshold           = each.value.threshold
  comparison_operator = "GreaterThanThreshold"
  treat_missing_data  = "notBreaching"
  tags                = var.tags
}
