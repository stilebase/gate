"""The AWS install's way in for CloudFront (CI's aws-instance job): the load balancer lets in CloudFront's VPC origin
security group, never an address range, in the CloudFormation template and the Terraform module alike, and the
template's function that finds that group answers CloudFormation in every case.

    python3 deploy/aws/test/network.py
"""

import pathlib
import re
import sys
import types

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[3]
GROUP = "CloudFront-VPCOrigins-Service-SG"
failures: list[str] = []


def check(ok: bool, what: str) -> None:
    print(("ok:   " if ok else "FAIL: ") + what)
    if not ok:
        failures.append(what)


class CfnLoader(yaml.SafeLoader):
    pass


CfnLoader.add_multi_constructor("!", lambda loader, suffix, node: None)


def template_checks() -> str:
    template = yaml.load((ROOT / "deploy/aws/cloudformation/gate.yaml").read_text(), Loader=CfnLoader)
    resources = template["Resources"]
    lb = resources["LoadBalancerSecurityGroup"]["Properties"]
    check("SecurityGroupIngress" not in lb, "template: the load balancer's group has no rule of its own (no address range)")
    ins = [
        (name, r["Properties"])
        for name, r in resources.items()
        if r["Type"] == "AWS::EC2::SecurityGroupIngress"
        and r["Properties"].get("GroupId") == {"Fn::GetAtt": ["LoadBalancerSecurityGroup", "GroupId"]}
    ]
    check(len(ins) == 1, "template: one way into the load balancer")
    if ins:
        rule = ins[0][1]
        check(
            rule.get("SourceSecurityGroupId") == {"Fn::GetAtt": ["CloudFrontGroup", "GroupId"]},
            "template: from the group CloudFrontGroup finds",
        )
        check("CidrIp" not in rule and "CidrIpv6" not in rule, "template: never from an address range")
        check((rule.get("FromPort"), rule.get("ToPort")) == (80, 80), "template: on the listener's port, 80")
    custom = resources.get("CloudFrontGroup", {})
    check(custom.get("DependsOn") == "VpcOrigin", "template: the group looked for once the VPC origin exists")
    check(
        custom.get("Properties", {}).get("VpcId") == {"Ref": "VpcId"}, "template: looked for in the gates' VPC"
    )
    check(
        not any("VpcCidr" in name for name in template["Parameters"]), "template: no address-range parameter left"
    )
    code = resources.get("CloudFrontGroupFunction", {}).get("Properties", {}).get("Code", {}).get("ZipFile")
    check(isinstance(code, str), "template: the function that finds the group is there")
    return code or ""


class Context:
    def __init__(self, millis: list[int]) -> None:
        self._millis = millis

    def get_remaining_time_in_millis(self) -> int:
        return self._millis.pop(0) if self._millis else 0


def run(code: str, event: dict, groups, millis: list[int]) -> list[tuple]:
    """The function's handler with Lambda's boto3 and cfnresponse stood in for; what it sent CloudFormation."""
    sent: list[tuple] = []
    cfnresponse = types.ModuleType("cfnresponse")
    cfnresponse.SUCCESS, cfnresponse.FAILED = "SUCCESS", "FAILED"
    cfnresponse.send = lambda event, context, status, data, physical=None, noEcho=False, reason=None: sent.append(
        (status, data, physical, reason)
    )
    calls: list[dict] = []

    class Ec2:
        def describe_security_groups(self, Filters):
            calls.append(Filters)
            answer = groups.pop(0) if isinstance(groups, list) else groups
            if isinstance(answer, Exception):
                raise answer
            return {"SecurityGroups": answer}

    boto3 = types.ModuleType("boto3")
    boto3.client = lambda name: Ec2()
    time = types.ModuleType("time")
    time.sleep = lambda seconds: None
    saved = {name: sys.modules.get(name) for name in ("boto3", "cfnresponse", "time")}
    sys.modules.update(boto3=boto3, cfnresponse=cfnresponse, time=time)
    try:
        scope: dict = {}
        exec(compile(code, "index.py", "exec"), scope)
        scope["handler"](event, Context(millis))
    finally:
        for name, module in saved.items():
            if module is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = module
    for filters in calls:
        check(
            {f["Name"]: f["Values"] for f in filters} == {"vpc-id": ["vpc-1"], "group-name": [GROUP]},
            "function: asks for the group by its name, in the VPC",
        )
    return sent


def function_checks(code: str) -> None:
    create = {"RequestType": "Create", "ResourceProperties": {"VpcId": "vpc-1"}}
    sent = run(code, create, [[], [{"GroupId": "sg-cf"}]], [600000, 600000])
    check(sent == [("SUCCESS", {"GroupId": "sg-cf"}, "sg-cf", None)], "function: waits for the group, then answers it")
    sent = run(code, create, [[], []], [600000, 600000, 20000])
    check(
        len(sent) == 1 and sent[0][0] == "FAILED" and "didn't appear" in (sent[0][3] or ""),
        "function: answers FAILED, saying why, before its time runs out",
    )
    sent = run(code, create, [RuntimeError("UnauthorizedOperation"), [{"GroupId": "sg-cf"}]], [600000, 600000])
    check(sent == [("SUCCESS", {"GroupId": "sg-cf"}, "sg-cf", None)], "function: an error is tried again (a role just made)")
    sent = run(code, create, [RuntimeError("AccessDenied"), RuntimeError("AccessDenied")], [600000, 600000, 20000])
    check(
        len(sent) == 1 and sent[0][0] == "FAILED" and "AccessDenied" in (sent[0][3] or ""),
        "function: an error that lasts answers FAILED when the time is up, saying it (never leaves the stack waiting)",
    )
    delete = {"RequestType": "Delete", "PhysicalResourceId": "sg-cf", "ResourceProperties": {"VpcId": "vpc-1"}}
    sent = run(code, delete, RuntimeError("never asked"), [600000])
    check(sent == [("SUCCESS", {}, "sg-cf", None)], "function: a delete answers at once, keeping the group's id")


def terraform_checks() -> None:
    main = (ROOT / "deploy/aws/terraform/main.tf").read_text()
    block = re.search(r'resource "aws_security_group" "load_balancer" \{.*?\n\}', main, re.S)
    check(block is not None and not re.search(r"^\s*ingress\s*\{", block.group(0), re.M), "module: the load balancer's group has no rule of its own")
    rule = re.search(r'resource "aws_vpc_security_group_ingress_rule" "load_balancer_from_cloudfront" \{.*?\n\}', main, re.S)
    check(
        rule is not None
        and "security_group_id            = aws_security_group.load_balancer.id" in rule.group(0)
        and "referenced_security_group_id = data.aws_security_group.cloudfront.id" in rule.group(0)
        and "cidr" not in rule.group(0),
        "module: one way in, from CloudFront's group",
    )
    data = re.search(r'data "aws_security_group" "cloudfront" \{.*?\n\}', main, re.S)
    check(
        data is not None
        and f'name       = "{GROUP}"' in data.group(0)
        and "vpc_id     = var.vpc_id" in data.group(0)
        and "depends_on = [aws_cloudfront_vpc_origin.gates]" in data.group(0),
        "module: the group read in the gates' VPC, once the VPC origin exists",
    )
    ways_in = re.findall(r'"aws_vpc_security_group_ingress_rule"|"aws_security_group_rule"', main)
    check(len(ways_in) == 1, "module: no other rule added to a group")


# EC2 refuses a security group's or a rule's description with any other character (an apostrophe, say): the stack or
# the apply fails
EC2_TEXT = re.compile(r"^[a-zA-Z0-9 ._\-:/()#,@\[\]+=&;{}!$*]*$")


def description_checks() -> None:
    template = yaml.load((ROOT / "deploy/aws/cloudformation/gate.yaml").read_text(), Loader=CfnLoader)
    texts = []
    for resource in template["Resources"].values():
        if resource.get("Type", "").startswith("AWS::EC2::SecurityGroup"):
            props = resource.get("Properties", {})
            texts += [props.get("GroupDescription"), props.get("Description")]
            for rule in props.get("SecurityGroupIngress", []) + props.get("SecurityGroupEgress", []):
                texts.append(rule.get("Description"))
    texts = [t for t in texts if isinstance(t, str)]
    check(bool(texts) and all(EC2_TEXT.match(t) for t in texts), f"template: security group descriptions EC2 takes {texts}")
    main = (ROOT / "deploy/aws/terraform/main.tf").read_text()
    blocks = re.findall(r'resource "aws_(?:security_group|vpc_security_group_\w+_rule)" "\w+" \{.*?\n\}', main, re.S)
    found = [d for b in blocks for d in re.findall(r'description\s*=\s*"([^"]*)"', b)]
    check(bool(found) and all(EC2_TEXT.match(t) for t in found), f"module: security group descriptions EC2 takes {found}")


code = template_checks()
if code:
    function_checks(code)
terraform_checks()
description_checks()
if failures:
    print(f"{len(failures)} check(s) failed")
    sys.exit(1)
print("every check passed")
