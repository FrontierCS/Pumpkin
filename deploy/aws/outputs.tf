output "settings_parameter_arn" {
  description = "The ARN of the SSM parameter of the controller's settings. `pumpkin-admin install ec2 --settings` takes it."
  value       = aws_ssm_parameter.settings.arn
}

output "client_config" {
  description = "The `[controllers.<name>.aws]` table of each member's machine's `pumpkin.toml`, beside its `[upstreams]`."
  value       = "[controllers.${var.name}.aws]\nregion = ${jsonencode(local.region)}\n"
}

resource "aws_iam_policy" "client" {
  name        = "${local.prefix}-client"
  description = "What the machine of a person needs to reach its Pumpkin controller"
  policy = templatefile("${path.module}/policies/client.json.tftpl", {
    controller_instance_arn = "${local.ec2}:instance/${aws_instance.controller.id}"
  })
}

output "client_policy_arn" {
  description = "The managed IAM policy that each member's machine needs to reach the controller, which the team's root or an administrator attaches to the machine's role or user."
  value       = aws_iam_policy.client.arn
}

output "modal_secret_command" {
  description = "One-time command each Modal workspace runs to create the ECR pull secret."
  value = length(aws_iam_role.modal_pull) > 0 ? join(" ", [
    "modal secret create",
    local.modal_secret,
    "AWS_ROLE_ARN=${aws_iam_role.modal_pull[0].arn}",
    "AWS_REGION=${local.region}",
  ]) : null
}

