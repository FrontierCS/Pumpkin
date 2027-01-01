locals {
  modal_secret = "${local.prefix}-registry"
  modal_config = length(var.modal_workspaces) == 0 ? "" : <<-EOT

    [controllers.${var.name}.providers.modal.program]
    program = "./providers/pumpkin-modal" # The example's, which the team copies.
    images = { registry = "aws", repository = ${jsonencode(aws_ecr_repository.images["roles"].name)} }
    settings = { environment = "main", environment_id = "", secret = ${jsonencode(local.modal_secret)} } # The first run says the ID.
    files = { config = "~/.modal.toml" }
    # Then a table [controllers.${var.name}.providers.modal.program.classes.<name>] for each class.
  EOT
}

output "client_config" {
  description = "The tables of the controller for the `pumpkin.toml` that the team commits, beside its `[upstreams]`, for machines in the VPC. One that `ssh_from` lists takes the public address instead."
  value       = <<-EOT
    [controllers.${var.name}]
    address = "ssh://pumpkin@${aws_network_interface.controller.private_ip}" # from an address in `ssh_from`: "ssh://pumpkin@${aws_eip.controller.public_ip}"
    start = ["sh", "-c", '''
    found=$(aws ec2 describe-instances --region ${local.region} \
        --filters Name=network-interface.network-interface-id,Values=${aws_network_interface.controller.id} \
        --query 'Reservations[].Instances[].[InstanceId, State.Name]' --output text) || exit
    set -- $found
    case $2 in
    "") echo "AWS shows these credentials no such machine: use those of its account, or if an update replaces it, try again in some minutes" >&2; exit 1 ;;
    stopped) aws ec2 start-instances --region ${local.region} --instance-ids "$1" && echo "$1 was stopped, and is starting" >&2 ;;
    stopping | shutting-down) echo "$1 is $2, so nothing can start it yet" >&2 ;; # No failure, as a command runs this again.
    *) echo "$1 is on, though it may still be booting" >&2 ;;
    esac
    ''']
    ${local.modal_config}
  EOT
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

output "driver" {
  description = "What a provider on AWS needs to know of the machine that runs the team's drivers, and of the repository that they push the sandboxes' images to."
  value = {
    role_name         = aws_iam_role.controller.name
    role_arn          = aws_iam_role.controller.arn
    security_group_id = aws_security_group.controller.id
    repository_arn    = aws_ecr_repository.images["roles"].arn
  }
}

output "modal_secret_command" {
  description = "The command by which each Modal workspace makes the secret that it pulls the roles' images with, once."
  value = length(aws_iam_role.modal_pull) > 0 ? join(" ", [
    "modal secret create",
    local.modal_secret,
    "AWS_ROLE_ARN=${aws_iam_role.modal_pull[0].arn}",
    "AWS_REGION=${local.region}",
  ]) : null
}

