"""Writes gate.yaml, the AWS install's CloudFormation template (deploy/aws/README.md).

    python3 deploy/aws/cloudformation/build.py                  the repository's copy (the version in Cargo.toml,
                                                                no binary checksum: the release's own fills it;
                                                                never deployed itself)
    python3 deploy/aws/cloudformation/build.py --check          fails when gate.yaml isn't what this writes (CI)
    python3 deploy/aws/cloudformation/build.py --sha256 <hex> --out <file>
                                                                a release's template: its binary's SHA-256 (arm64)

A template belongs to one release: it pins that release's binary and instance script. Upgrading is a stack update
with the new release's template.
"""

import argparse
import hashlib
import pathlib
import re
import sys

import yaml

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SCRIPT = ROOT / "deploy/aws/instance/gate-instance.sh"
NAMESPACE = "Stilebase/Gate"
GROUP = "Gates"  # the group's logical id: instances signal it
INSTANCE_TYPES = [
    f"{family}.{size}"
    for family in ("t4g", "c7g", "m7g")
    for size in ("small", "medium", "large", "xlarge", "2xlarge")
    if not (family != "t4g" and size in ("small",))
]
HOST = r"^$|^[A-Za-z0-9]([A-Za-z0-9.-]{0,251}[A-Za-z0-9])?(:[0-9]{1,5})?$"
# a secret's full ARN, with Secrets Manager's six-character suffix: the gates may read that secret only
SECRET_ARN = r"^$|arn:aws[a-z-]*:secretsmanager:[a-z0-9-]+:[0-9]{12}:secret:[A-Za-z0-9/_+=.@-]+-[A-Za-z0-9]{6}$"


# The custom resource CloudFrontGroup's code: the VPC's CloudFront-VPCOrigins-Service-SG, waited for (CloudFront makes it
# with the VPC origin), within the function's 15 minutes.
CLOUDFRONT_GROUP_FUNCTION = """import time
import boto3
import cfnresponse

NAME = "CloudFront-VPCOrigins-Service-SG"


def handler(event, context):
    if event["RequestType"] == "Delete":
        cfnresponse.send(event, context, cfnresponse.SUCCESS, {}, event.get("PhysicalResourceId"))
        return
    vpc = event.get("ResourceProperties", {}).get("VpcId", "")
    reason = f"{NAME} didn't appear in {vpc}: CloudFront makes it with the VPC's first VPC origin"
    # an error is tried again until the time is up (a role just made, a throttle): the stack hears back either way,
    # or it waits an hour
    while context.get_remaining_time_in_millis() > 30000:
        try:
            found = boto3.client("ec2").describe_security_groups(
                Filters=[{"Name": "vpc-id", "Values": [vpc]}, {"Name": "group-name", "Values": [NAME]}]
            )["SecurityGroups"]
        except Exception as error:
            print(f"looking for {NAME}: {error}")
            reason = f"looking for {NAME} failed: {error}"[:250]
            found = []
        if found:
            group = found[0]["GroupId"]
            cfnresponse.send(event, context, cfnresponse.SUCCESS, {"GroupId": group}, group)
            return
        time.sleep(15)
    cfnresponse.send(event, context, cfnresponse.FAILED, {}, event.get("PhysicalResourceId", "none"), reason=reason)
"""


def ref(name: str) -> dict:
    return {"Ref": name}


def sub(text: str) -> dict:
    return {"Fn::Sub": text}


def att(name: str, attribute: str) -> dict:
    return {"Fn::GetAtt": [name, attribute]}


def if_(condition: str, yes, no) -> dict:
    return {"Fn::If": [condition, yes, no]}


NO = ref("AWS::NoValue")


def user_data(version: str, sha256: str, script_sha256: str) -> dict:
    """The instance's boot: its settings as data, then the release's instance script, checked, run."""
    return {
        "Fn::Base64": sub(
            f"""#!/bin/bash
set -euo pipefail
install -d -m 755 /etc/stilebase-gate
cat >/etc/stilebase-gate/stack.env <<'SETTINGS'
GATE_VERSION={version}
GATE_SHA256={sha256}
AWS_REGION=${{AWS::Region}}
LAUNCH_HOOK=gate-launch
TERMINATE_HOOK=gate-terminate
CFN_STACK=${{AWS::StackName}}
CFN_RESOURCE={GROUP}
METRICS_NAMESPACE={NAMESPACE}
TARGET_GROUP_ARN=${{TargetGroup}}
KEY_SECRET_ARN=${{KeySecret}}
ORIGIN_SECRET_ARN=${{OriginSecret}}
UPSTREAM=${{Upstream}}
UPSTREAM_HOST=${{UpstreamHost}}
UPSTREAM_TLS_NAME=${{UpstreamTlsName}}
UPSTREAM_HEADERS_SECRET_ARN=${{UpstreamHeadersSecretArn}}
DOMAIN=${{Domain}}
API_URL=${{ApiUrl}}
SETTINGS
script=$(mktemp)
curl -sSfL --retry 5 --retry-all-errors -m 60 -o "$script" \\
  https://raw.githubusercontent.com/stilebase/gate/v{version}/deploy/aws/instance/gate-instance.sh
echo "{script_sha256}  $script" | sha256sum -c -
exec bash "$script" boot
"""
        )
    }


SSM_AGENT = [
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


class NoAliases(yaml.SafeDumper):
    """A value used twice (NO) written out twice: CloudFormation refuses YAML aliases (&id001)."""

    def ignore_aliases(self, data: object) -> bool:
        return True


def _text(dumper: yaml.SafeDumper, value: str) -> yaml.ScalarNode:
    """Several lines (the function's code) as a block, readable in the template."""
    style = "|" if "\n" in value and not value.endswith(" ") else None
    return dumper.represent_scalar("tag:yaml.org,2002:str", value, style=style)


NoAliases.add_representer(str, _text)


def template(version: str, sha256: str) -> dict:
    script_sha256 = hashlib.sha256(SCRIPT.read_bytes()).hexdigest()
    parameters = {
        "Upstream": {
            "Type": "String",
            "Description": "Your site (the origin the gate sends requests on to): https://origin.example.com",
            "AllowedPattern": r"^https?://[A-Za-z0-9]([A-Za-z0-9.-]{0,251}[A-Za-z0-9])?(:[0-9]{1,5})?$",
        },
        "Domain": {
            "Type": "String",
            "Default": "",
            "Description": "With an install key: your site's domain (shop.example.com). Empty with a site key.",
            "AllowedPattern": HOST,
        },
        "UpstreamHost": {
            "Type": "String",
            "Default": "",
            "Description": "Optional: the Host header sent to your site (default: the visitor's)",
            "AllowedPattern": HOST,
        },
        "UpstreamTlsName": {
            "Type": "String",
            "Default": "",
            "Description": "Optional: the name your site's certificate is checked against",
            "AllowedPattern": HOST,
        },
        "UpstreamHeadersSecretArn": {
            "Type": "String",
            "Default": "",
            "Description": "Optional: the full ARN of a secret with headers added to every request to your site (Name: value per line)",
            "AllowedPattern": SECRET_ARN,
        },
        "SecretsKmsKeyArn": {
            "Type": "String",
            "Default": "",
            "Description": "Optional: the KMS key your upstream headers secret is encrypted with, when it isn't AWS's own",
            "AllowedPattern": r"^$|^arn:aws[a-z-]*:kms:[a-z0-9-]+:[0-9]{12}:key/[A-Za-z0-9-]+$",
        },
        "ApiUrl": {
            "Type": "String",
            "Default": "",
            "Description": "Leave empty (Stilebase's own)",
            "AllowedPattern": r"^$|^https://[A-Za-z0-9.-]+$",
        },
        "VpcId": {"Type": "AWS::EC2::VPC::Id", "Description": "The VPC the gates run in"},
        "SubnetIds": {
            "Type": "List<AWS::EC2::Subnet::Id>",
            "Description": "Private subnets in two zones or more, reaching the internet through a NAT gateway "
            "(your site's allow-list gets the NAT's address)",
        },
        "InstanceType": {
            "Type": "String",
            "Default": "t4g.small",
            "AllowedValues": INSTANCE_TYPES,
            "Description": "Each gate's instance (Graviton): its memory sets the requests at once it holds",
        },
        "MinSize": {
            "Type": "Number",
            "Default": 2,
            "MinValue": 2,
            "Description": "The fewest gates (never fewer than 2)",
        },
        "MaxSize": {"Type": "Number", "Default": 6, "MinValue": 2, "MaxValue": 100, "Description": "The most gates"},
        "ImageId": {
            "Type": "AWS::SSM::Parameter::Value<AWS::EC2::Image::Id>",
            "Default": "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64",
            "Description": "Leave as it is: Amazon Linux 2023 for Graviton",
        },
    }
    conditions = {
        "HasUpstreamHeaders": {"Fn::Not": [{"Fn::Equals": [ref("UpstreamHeadersSecretArn"), ""]}]},
        "HasKmsKey": {"Fn::Not": [{"Fn::Equals": [ref("SecretsKmsKeyArn"), ""]}]},
    }
    rules = {
        # an update replaces gates one at a time, keeping MinSize in service: below MaxSize
        "SizesLeaveRoom": {
            "Assertions": [
                {
                    "Assert": {"Fn::Not": [{"Fn::Equals": [ref("MinSize"), ref("MaxSize")]}]},
                    "AssertDescription": "MaxSize must be larger than MinSize (an update replaces gates one at a time)",
                }
            ]
        }
    }
    # the owner's secret as given, with or without Secrets Manager's random suffix
    secrets = [
        ref("KeySecret"),
        ref("OriginSecret"),
        if_("HasUpstreamHeaders", ref("UpstreamHeadersSecretArn"), NO),
    ]
    group_arn = sub("arn:${AWS::Partition}:autoscaling:${AWS::Region}:${AWS::AccountId}:autoScalingGroup:*")
    resources = {
        # The owner puts their key in it, outside CloudFormation: never change these properties (an update would
        # write the secret again, and the gates would lose the key). Created with a random value, which the gate
        # reads as no key (every request passes) until the owner's; kept if it's ever replaced.
        "KeySecret": {
            "Type": "AWS::SecretsManager::Secret",
            "UpdateReplacePolicy": "Retain",
            # deleted with the stack (the README's Removing), kept only if replaced
            "Metadata": {"cfn-lint": {"config": {"ignore_checks": ["W3011"]}}},
            "Properties": {
                "Description": sub("The Stilebase key of the gates of ${AWS::StackName}: put yours in it"),
                "GenerateSecretString": {"PasswordLength": 32, "ExcludePunctuation": True},
            },
        },
        "OriginSecret": {
            "Type": "AWS::SecretsManager::Secret",
            "Properties": {
                "Description": sub(
                    "The secret CloudFront sends the gates of ${AWS::StackName} (X-Stilebase-Origin)"
                ),
                "GenerateSecretString": {"PasswordLength": 64, "ExcludePunctuation": True},
            },
        },
        "LoadBalancerSecurityGroup": {
            "Type": "AWS::EC2::SecurityGroup",
            "Properties": {
                "GroupDescription": "Stilebase gates load balancer - CloudFront VPC origin only",
                # its one way in, LoadBalancerFromCloudFront: from the security group CloudFront makes for VPC origins
                "VpcId": ref("VpcId"),
            },
        },
        "GateSecurityGroup": {
            "Type": "AWS::EC2::SecurityGroup",
            "Properties": {
                "GroupDescription": "Stilebase gates - their load balancer only (requests on 8080, health checks on 8081)",
                "VpcId": ref("VpcId"),
                "SecurityGroupIngress": [
                    {
                        "IpProtocol": "tcp",
                        "FromPort": port,
                        "ToPort": port,
                        "SourceSecurityGroupId": ref("LoadBalancerSecurityGroup"),
                    }
                    for port in (8080, 8081)
                ],
            },
        },
        "LoadBalancer": {
            "Type": "AWS::ElasticLoadBalancingV2::LoadBalancer",
            "Properties": {
                "Type": "network",
                "Scheme": "internal",
                "Subnets": ref("SubnetIds"),
                "SecurityGroups": [ref("LoadBalancerSecurityGroup")],
                "LoadBalancerAttributes": [{"Key": "load_balancing.cross_zone.enabled", "Value": "true"}],
            },
        },
        "TargetGroup": {
            "Type": "AWS::ElasticLoadBalancingV2::TargetGroup",
            "Properties": {
                "Protocol": "TCP",
                "Port": 8080,
                "VpcId": ref("VpcId"),
                "TargetType": "instance",
                "HealthCheckProtocol": "HTTP",
                "HealthCheckPort": "8081",
                "HealthCheckPath": "/healthz/ready",
                "HealthCheckIntervalSeconds": 10,
                "HealthyThresholdCount": 2,
                "UnhealthyThresholdCount": 2,
                "TargetGroupAttributes": [
                    # CloudFront's origin keep-alive (60 s) + the gate's drain (65 s) + its paid budget, and room
                    {"Key": "deregistration_delay.timeout_seconds", "Value": "170"},
                    # the gate trusts CloudFront by its origin secret, never by the address: the load balancer's own
                    # address reaches it, which its security group allows
                    {"Key": "preserve_client_ip.enabled", "Value": "false"},
                ],
            },
        },
        "Listener": {
            "Type": "AWS::ElasticLoadBalancingV2::Listener",
            "Properties": {
                "LoadBalancerArn": ref("LoadBalancer"),
                "Protocol": "TCP",
                "Port": 80,
                "DefaultActions": [{"Type": "forward", "TargetGroupArn": ref("TargetGroup")}],
            },
        },
        "VpcOrigin": {
            "Type": "AWS::CloudFront::VpcOrigin",
            "DependsOn": "Listener",
            "Properties": {
                "VpcOriginEndpointConfig": {
                    "Name": sub("${AWS::StackName}-gates"),
                    "Arn": ref("LoadBalancer"),
                    "HTTPPort": 80,
                    "HTTPSPort": 443,
                    "OriginProtocolPolicy": "http-only",
                }
            },
        },
        # CloudFront reaches a VPC origin from a security group of its own in the VPC
        # (CloudFront-VPCOrigins-Service-SG), made with the VPC's first VPC origin: never from the VPC's address range.
        # A template can't name a group made outside it, so a function finds it once the VPC origin exists.
        "CloudFrontGroupRole": {
            "Type": "AWS::IAM::Role",
            "Properties": {
                "AssumeRolePolicyDocument": {
                    "Version": "2012-10-17",
                    "Statement": [
                        {"Effect": "Allow", "Principal": {"Service": "lambda.amazonaws.com"}, "Action": "sts:AssumeRole"}
                    ],
                },
                "Policies": [
                    {
                        "PolicyName": "find-cloudfront-group",
                        "PolicyDocument": {
                            "Version": "2012-10-17",
                            "Statement": [
                                {"Effect": "Allow", "Action": "ec2:DescribeSecurityGroups", "Resource": "*"},
                                {
                                    "Effect": "Allow",
                                    "Action": ["logs:CreateLogGroup", "logs:CreateLogStream", "logs:PutLogEvents"],
                                    "Resource": sub(
                                        "arn:${AWS::Partition}:logs:${AWS::Region}:${AWS::AccountId}:log-group:/aws/lambda/${AWS::StackName}-*"
                                    ),
                                },
                            ],
                        },
                    }
                ],
            },
        },
        "CloudFrontGroupFunction": {
            "Type": "AWS::Lambda::Function",
            "Properties": {
                "Description": "Finds the security group CloudFront reaches VPC origins from (runs at stack changes only)",
                "Runtime": "python3.13",
                "Architectures": ["arm64"],
                "Handler": "index.handler",
                "MemorySize": 128,
                "Timeout": 900,
                "Role": att("CloudFrontGroupRole", "Arn"),
                "Code": {"ZipFile": CLOUDFRONT_GROUP_FUNCTION},
            },
        },
        "CloudFrontGroup": {
            "Type": "Custom::CloudFrontVpcOriginGroup",
            "DependsOn": "VpcOrigin",
            "Properties": {"ServiceToken": att("CloudFrontGroupFunction", "Arn"), "VpcId": ref("VpcId")},
        },
        "LoadBalancerFromCloudFront": {
            "Type": "AWS::EC2::SecurityGroupIngress",
            "Properties": {
                "Description": "CloudFront VPC origin (CloudFront-VPCOrigins-Service-SG)",
                "GroupId": att("LoadBalancerSecurityGroup", "GroupId"),
                "IpProtocol": "tcp",
                "FromPort": 80,
                "ToPort": 80,
                "SourceSecurityGroupId": att("CloudFrontGroup", "GroupId"),
            },
        },
        "Role": {
            "Type": "AWS::IAM::Role",
            "Properties": {
                "AssumeRolePolicyDocument": {
                    "Version": "2012-10-17",
                    "Statement": [
                        {"Effect": "Allow", "Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"}
                    ],
                },
                "Policies": [
                    {
                        "PolicyName": "gate",
                        "PolicyDocument": {
                            "Version": "2012-10-17",
                            "Statement": [
                                {"Effect": "Allow", "Action": "secretsmanager:GetSecretValue", "Resource": secrets},
                                # Run Command (the attach script runs the install check through it) and Session
                                # Manager, and State Manager, patching and inventory where the account uses them:
                                # AmazonSSMManagedInstanceCore's actions without GetParameter(s), which read every SSM
                                # parameter in the account (other applications' secrets among them).
                                {"Effect": "Allow", "Action": SSM_AGENT, "Resource": "*"},
                                if_(
                                    "HasKmsKey",
                                    {
                                        "Effect": "Allow",
                                        "Action": "kms:Decrypt",
                                        "Resource": ref("SecretsKmsKeyArn"),
                                        "Condition": {
                                            "StringEquals": {
                                                "kms:ViaService": sub("secretsmanager.${AWS::Region}.amazonaws.com")
                                            }
                                        },
                                    },
                                    NO,
                                ),
                                {
                                    "Effect": "Allow",
                                    "Action": [
                                        "autoscaling:CompleteLifecycleAction",
                                        "autoscaling:RecordLifecycleActionHeartbeat",
                                        "autoscaling:SetInstanceHealth",
                                    ],
                                    "Resource": group_arn,
                                    # only this stack's groups (a group replaced on an update has a new name)
                                    "Condition": {
                                        "StringEquals": {"autoscaling:ResourceTag/stilebase:stack": ref("AWS::StackName")}
                                    },
                                },
                                {
                                    "Effect": "Allow",
                                    "Action": [
                                        "autoscaling:DescribeAutoScalingInstances",
                                        "autoscaling:DescribeAutoScalingGroups",
                                        "elasticloadbalancing:DescribeTargetHealth",
                                    ],
                                    "Resource": "*",
                                },
                                {
                                    "Effect": "Allow",
                                    "Action": ["cloudformation:SignalResource", "cloudformation:DescribeStacks"],
                                    "Resource": ref("AWS::StackId"),
                                },
                                {
                                    "Effect": "Allow",
                                    "Action": "cloudwatch:PutMetricData",
                                    "Resource": "*",
                                    "Condition": {"StringEquals": {"cloudwatch:namespace": NAMESPACE}},
                                },
                            ],
                        },
                    }
                ],
            },
        },
        "InstanceProfile": {"Type": "AWS::IAM::InstanceProfile", "Properties": {"Roles": [ref("Role")]}},
        "LaunchTemplate": {
            "Type": "AWS::EC2::LaunchTemplate",
            "Properties": {
                "LaunchTemplateData": {
                    "ImageId": ref("ImageId"),
                    "InstanceType": ref("InstanceType"),
                    "IamInstanceProfile": {"Arn": att("InstanceProfile", "Arn")},
                    "SecurityGroupIds": [ref("GateSecurityGroup")],
                    "MetadataOptions": {"HttpTokens": "required", "HttpPutResponseHopLimit": 1},
                    "UserData": user_data(version, sha256, script_sha256),
                    "TagSpecifications": [
                        {"ResourceType": "instance", "Tags": [{"Key": "Name", "Value": sub("${AWS::StackName}-gate")}]}
                    ],
                }
            },
        },
        GROUP: {
            "Type": "AWS::AutoScaling::AutoScalingGroup",
            "CreationPolicy": {"ResourceSignal": {"Count": ref("MinSize"), "Timeout": "PT15M"}},
            # an update (a new release's template, another size) replaces the gates one at a time in the same group,
            # each new gate signalling once the load balancer serves through it; a gate that doesn't within 15 minutes
            # rolls the update back. Scaling waits meanwhile (only gates launched from the new template signal), and with more gates
            # than MinSize, each is stopped before its replacement starts: one gate fewer at a time (CloudFormation
            # keeps only MinInstancesInService): update at a quiet time.
            "UpdatePolicy": {
                "AutoScalingRollingUpdate": {
                    "MaxBatchSize": 1,
                    "MinInstancesInService": ref("MinSize"),
                    "PauseTime": "PT15M",
                    "WaitOnResourceSignals": True,
                    "SuspendProcesses": [
                        "AlarmNotification",
                        "ScheduledActions",
                        "AZRebalance",
                        "HealthCheck",
                        "ReplaceUnhealthy",
                    ],
                }
            },
            "Properties": {
                "MinSize": ref("MinSize"),
                "MaxSize": ref("MaxSize"),
                "VPCZoneIdentifier": ref("SubnetIds"),
                "LaunchTemplate": {
                    "LaunchTemplateId": ref("LaunchTemplate"),
                    "Version": att("LaunchTemplate", "LatestVersionNumber"),
                },
                "TargetGroupARNs": [ref("TargetGroup")],
                "HealthCheckType": "ELB",
                "HealthCheckGracePeriod": 300,
                "DefaultInstanceWarmup": 120,
                "Tags": [{"Key": "stilebase:stack", "Value": ref("AWS::StackName"), "PropagateAtLaunch": False}],
                "LifecycleHookSpecificationList": [
                    {
                        "LifecycleHookName": "gate-launch",
                        "LifecycleTransition": "autoscaling:EC2_INSTANCE_LAUNCHING",
                        "HeartbeatTimeout": 300,
                        "DefaultResult": "ABANDON",
                    },
                    {
                        "LifecycleHookName": "gate-terminate",
                        "LifecycleTransition": "autoscaling:EC2_INSTANCE_TERMINATING",
                        "HeartbeatTimeout": 240,
                        "DefaultResult": "CONTINUE",
                    },
                ],
            },
        },
        "ScaleOnCpu": {
            "Type": "AWS::AutoScaling::ScalingPolicy",
            "Properties": {
                "AutoScalingGroupName": ref(GROUP),
                "PolicyType": "TargetTrackingScaling",
                "TargetTrackingConfiguration": {
                    "PredefinedMetricSpecification": {"PredefinedMetricType": "ASGAverageCPUUtilization"},
                    "TargetValue": 80,
                },
            },
        },
        "ScaleOnLoad": {
            "Type": "AWS::AutoScaling::ScalingPolicy",
            "Properties": {
                "AutoScalingGroupName": ref(GROUP),
                "PolicyType": "TargetTrackingScaling",
                "TargetTrackingConfiguration": {
                    # requests in flight, a share of each gate's ceiling (its memory): a gate waiting on a slow site
                    # reaches it with CPU to spare
                    "CustomizedMetricSpecification": {
                        "Namespace": NAMESPACE,
                        "MetricName": "Load",
                        "Dimensions": [{"Name": "AutoScalingGroupName", "Value": ref(GROUP)}],
                        "Statistic": "Average",
                        "Unit": "Percent",
                    },
                    "TargetValue": 60,
                },
            },
        },
        "UnhealthyGatesAlarm": {
            "Type": "AWS::CloudWatch::Alarm",
            "Properties": {
                "AlarmDescription": "Gates failing their load balancer's health check",
                "Namespace": "AWS/NetworkELB",
                "MetricName": "UnHealthyHostCount",
                "Dimensions": [
                    {"Name": "LoadBalancer", "Value": att("LoadBalancer", "LoadBalancerFullName")},
                    {"Name": "TargetGroup", "Value": att("TargetGroup", "TargetGroupFullName")},
                ],
                "Statistic": "Maximum",
                "Period": 60,
                "EvaluationPeriods": 3,
                "Threshold": 0,
                "ComparisonOperator": "GreaterThanThreshold",
                "TreatMissingData": "notBreaching",
            },
        },
        "InternalFailuresAlarm": {
            "Type": "AWS::CloudWatch::Alarm",
            "Properties": {
                "AlarmDescription": "Failures inside the gates' own code (a bad release), never the site's or Stilebase's",
                "Namespace": NAMESPACE,
                "MetricName": "InternalFailures",
                "Dimensions": [{"Name": "AutoScalingGroupName", "Value": ref(GROUP)}],
                "Statistic": "Sum",
                "Period": 60,
                "EvaluationPeriods": 5,
                "DatapointsToAlarm": 2,
                "Threshold": 0,
                "ComparisonOperator": "GreaterThanThreshold",
                "TreatMissingData": "notBreaching",
            },
        },
        "UndecidedAlarm": {
            "Type": "AWS::CloudWatch::Alarm",
            "Properties": {
                "AlarmDescription": "Requests Stilebase gave the gates no usable decision for (passed, or a payment's 503)",
                "Namespace": NAMESPACE,
                "MetricName": "Undecided",
                "Dimensions": [{"Name": "AutoScalingGroupName", "Value": ref(GROUP)}],
                "Statistic": "Sum",
                "Period": 60,
                "EvaluationPeriods": 5,
                "DatapointsToAlarm": 3,
                "Threshold": 50,
                "ComparisonOperator": "GreaterThanThreshold",
                "TreatMissingData": "notBreaching",
            },
        },
    }
    outputs = {
        "VpcOriginId": {
            "Description": "The VPC origin to add to your distribution (the attach script does)",
            "Value": att("VpcOrigin", "Id"),
        },
        "KeySecretArn": {"Description": "Put your Stilebase key in this secret", "Value": ref("KeySecret")},
        "OriginSecretArn": {
            "Description": "CloudFront's X-Stilebase-Origin header carries this secret (the attach script sets it)",
            "Value": ref("OriginSecret"),
        },
        "GroupName": {"Description": "The gates' auto scaling group", "Value": ref(GROUP)},
        "LoadBalancerDnsName": {
            "Description": "The gates' load balancer: the domain of your distribution's origin for them (the attach script sets it)",
            "Value": att("LoadBalancer", "DNSName"),
        },
        "RollbackAlarms": {
            "Description": "Alarms for an update's rollback triggers (deploy/aws/README.md, Upgrading); never the "
            "Undecided one, which a Stilebase outage sets off",
            "Value": {"Fn::Join": [",", [att(name, "Arn") for name in ("UnhealthyGatesAlarm", "InternalFailuresAlarm")]]},
        },
    }
    return {
        "AWSTemplateFormatVersion": "2010-09-09",
        "Description": f"Stilebase gate {version} behind CloudFront: an auto scaling group of gates in your VPC, "
        "a CloudFront VPC origin in front (deploy/aws/README.md)",
        "Metadata": {
            "AWS::CloudFormation::Interface": {
                "ParameterGroups": [
                    {"Label": {"default": "Your site"}, "Parameters": ["Upstream", "Domain", "UpstreamHost", "UpstreamTlsName", "UpstreamHeadersSecretArn", "SecretsKmsKeyArn"]},
                    {"Label": {"default": "Network"}, "Parameters": ["VpcId", "SubnetIds"]},
                    {"Label": {"default": "Size"}, "Parameters": ["InstanceType", "MinSize", "MaxSize"]},
                    {"Label": {"default": "Leave as they are"}, "Parameters": ["ApiUrl", "ImageId"]},
                ]
            }
        },
        "Parameters": parameters,
        "Rules": rules,
        "Conditions": conditions,
        "Resources": resources,
        "Outputs": outputs,
    }


def render(version: str, sha256: str) -> str:
    head = (
        "# Generated by deploy/aws/cloudformation/build.py: change that, then run it. Never deploy this copy: deploy a\n"
        "# release's own (stilebase-gate-<version>-aws.yaml), pinned to its binary and its instance script.\n"
        if not sha256
        else f"# The AWS install's template for stilebase-gate {version} (deploy/aws/README.md).\n"
    )
    return head + yaml.dump(template(version, sha256), Dumper=NoAliases, sort_keys=False, width=120)


def cargo_version() -> str:
    text = (ROOT / "Cargo.toml").read_text()
    return re.search(r'^version = "([^"]+)"', text, re.M).group(1)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--sha256", default="")
    parser.add_argument("--version", default=None)
    parser.add_argument("--out", default=str(HERE / "gate.yaml"))
    args = parser.parse_args()
    if not re.fullmatch(r"([0-9a-f]{64})?", args.sha256):
        print("--sha256: 64 hex digits", file=sys.stderr)
        return 2
    text = render(args.version or cargo_version(), args.sha256)
    out = pathlib.Path(args.out)
    if args.check:
        if not out.exists() or out.read_text() != text:
            print(f"{out} isn't current: run python3 deploy/aws/cloudformation/build.py", file=sys.stderr)
            return 1
        return 0
    out.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
