variable "name" {
  description = "A name for this install's resources (the group, the load balancer, the secrets)"
  type        = string
  default     = "stilebase-gate"
  validation {
    condition     = can(regex("^[a-z0-9-]{1,24}$", var.name))
    error_message = "1 to 24 lowercase letters, digits or dashes."
  }
}

variable "gate_sha256" {
  description = "The SHA-256 of this release's arm64 binary (stilebase-gate-<version>-linux-aarch64.sha256 on its release page): every gate checks its download against it"
  type        = string
  validation {
    condition     = can(regex("^[0-9a-f]{64}$", var.gate_sha256))
    error_message = "64 lowercase hex digits."
  }
}

variable "key_secret_arn" {
  description = "Optional: the full ARN of a Secrets Manager secret you made, holding your Stilebase key (recommended: it outlives this module's resources). Empty: the module makes one for you to fill."
  type        = string
  default     = ""
  validation {
    condition     = var.key_secret_arn == "" || can(regex("^arn:aws[a-z-]*:secretsmanager:[a-z0-9-]+:[0-9]{12}:secret:[A-Za-z0-9/_+=.@-]+-[A-Za-z0-9]{6}$", var.key_secret_arn))
    error_message = "The secret's full ARN, ending in Secrets Manager's six-character suffix (…:secret:name-AbCdEf)."
  }
}

variable "upstream" {
  description = "Your site (the origin the gate sends requests on to): https://origin.example.com"
  type        = string
  validation {
    condition     = can(regex("^https?://[A-Za-z0-9]([A-Za-z0-9.-]{0,251}[A-Za-z0-9])?(:[0-9]{1,5})?$", var.upstream))
    error_message = "A scheme and a host (and a port), no path."
  }
}

variable "domain" {
  description = "With an install key: your site's domain (shop.example.com). Empty with a site key."
  type        = string
  default     = ""
}

variable "upstream_host" {
  description = "Optional: the Host header sent to your site (default: the visitor's)"
  type        = string
  default     = ""
}

variable "upstream_tls_name" {
  description = "Optional: the name your site's certificate is checked against"
  type        = string
  default     = ""
}

variable "upstream_headers_secret_arn" {
  description = "Optional: the full ARN of a secret with headers added to every request to your site (Name: value per line)"
  type        = string
  default     = ""
  validation {
    condition     = var.upstream_headers_secret_arn == "" || can(regex("^arn:aws[a-z-]*:secretsmanager:[a-z0-9-]+:[0-9]{12}:secret:[A-Za-z0-9/_+=.@-]+-[A-Za-z0-9]{6}$", var.upstream_headers_secret_arn))
    error_message = "The secret's full ARN, ending in Secrets Manager's six-character suffix (…:secret:name-AbCdEf)."
  }
}

variable "secrets_kms_key_arns" {
  description = "Optional: the KMS keys your own secrets (key_secret_arn, upstream_headers_secret_arn) are encrypted with, when not AWS's own"
  type        = list(string)
  default     = []
}

variable "api_url" {
  description = "Leave empty (Stilebase's own)"
  type        = string
  default     = ""
}

variable "vpc_id" {
  description = "The VPC the gates run in"
  type        = string
}

variable "subnet_ids" {
  description = "Private subnets in two zones or more, reaching the internet through a NAT gateway (your site's allow-list gets the NAT's address)"
  type        = list(string)
  validation {
    condition     = length(var.subnet_ids) >= 2
    error_message = "Two subnets or more, in different zones."
  }
}

variable "instance_type" {
  description = "Each gate's instance (Graviton t4g, c7g or m7g): its memory sets the requests at once it holds"
  type        = string
  default     = "t4g.small"
  validation {
    condition     = can(regex("^(t4g|c7g|m7g)\\.", var.instance_type))
    error_message = "A Graviton t4g, c7g or m7g type."
  }
}

variable "min_size" {
  description = "The fewest gates (never fewer than 2)"
  type        = number
  default     = 2
  validation {
    condition     = var.min_size >= 2
    error_message = "2 or more: one gate leaves no way around it for requests that take writes."
  }
}

variable "max_size" {
  description = "The most gates"
  type        = number
  default     = 6
}

variable "image_id" {
  description = "Leave empty: the latest Amazon Linux 2023 for Graviton"
  type        = string
  default     = ""
}

variable "tags" {
  description = "Tags for every resource"
  type        = map(string)
  default     = {}
}
