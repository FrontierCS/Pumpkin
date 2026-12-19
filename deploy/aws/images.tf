# Images are tagged by digest, so tags never move. Only the controller accesses `cache`.
resource "aws_ecr_repository" "images" {
  for_each = toset(["roles", "sandboxd", "cache"])

  name                 = "${local.prefix}/${each.key}"
  image_tag_mutability = "IMMUTABLE"
  force_delete         = true
}

resource "aws_ecr_lifecycle_policy" "images" {
  for_each = aws_ecr_repository.images

  repository = each.value.name
  policy = jsonencode({
    rules = concat(
      [{
        rulePriority = 1
        description  = "Expire untagged images after push"
        selection = {
          tagStatus   = "untagged"
          countType   = "sinceImagePushed"
          countUnit   = "days"
          countNumber = each.key != "sandboxd" && var.image_retention_days != null ? min(14, var.image_retention_days) : 14
        }
        action = { type = "expire" }
      }],
      each.key != "sandboxd" && var.image_retention_days != null ? [{
        rulePriority = 2
        description  = "Expire images ${var.image_retention_days} days after their last pull"
        selection = {
          tagStatus = "any"
          # Falls back to push time if never pulled:
          # https://docs.aws.amazon.com/AmazonECR/latest/userguide/LifecyclePolicies.html
          countType   = "sinceImagePulled"
          countUnit   = "days"
          countNumber = var.image_retention_days
        }
        action = { type = "expire" }
      }] : [],
    )
  })
}

# Modal pulls with this role through its OIDC token, only for `modal_workspaces`, because images
# hold hidden data. The account's OIDC provider is made once (README.md).
data "aws_iam_openid_connect_provider" "modal" {
  count = length(var.modal_workspaces) > 0 ? 1 : 0
  url   = "https://oidc.modal.com"
}

resource "aws_iam_role" "modal_pull" {
  count       = length(data.aws_iam_openid_connect_provider.modal)
  name        = "${local.prefix}-modal-pull"
  description = "Modal, for the team's workspaces: pull the roles' images"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Federated = data.aws_iam_openid_connect_provider.modal[0].arn }
      Action    = "sts:AssumeRoleWithWebIdentity"
      Condition = {
        StringEquals = { "oidc.modal.com:aud" = "oidc.modal.com" }
        # Modal's subject starts with the workspace ID; any listed workspace matches.
        StringLike = { "oidc.modal.com:sub" = [for workspace in var.modal_workspaces : "modal:workspace_id:${workspace}:*"] }
      }
    }]
  })
}

resource "aws_iam_role_policy" "modal_pull" {
  count = length(aws_iam_role.modal_pull)
  name  = "pull"
  role  = aws_iam_role.modal_pull[0].id
  policy = templatefile("${path.module}/policies/modal-pull.json.tftpl", {
    modal_repository_arn = aws_ecr_repository.images["roles"].arn
  })
}

# A deployment whose state holds the role and its policy without a `count` index moves them to
# index 0.
moved {
  from = aws_iam_role.modal_pull
  to   = aws_iam_role.modal_pull[0]
}

moved {
  from = aws_iam_role_policy.modal_pull
  to   = aws_iam_role_policy.modal_pull[0]
}
