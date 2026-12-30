# The team's sandboxes on EC2, by a copy of `sandboxes` that it owns.

module "sandboxes" {
  source = "../sandboxes"

  name      = "pumpkin-${local.name}"
  subnet_id = local.subnet_id
  driver    = module.pumpkin.driver
  # Where a plain `curl` gets the team's copy, such as at a commit of its repository on GitHub.
  program = "https://example.org/pumpkin-ec2 ${filesha256("../sandboxes/pumpkin-ec2")}"

  classes = {
    compute = {
      instance_type = "c6a.2xlarge"
      cpu_features  = ["abm", "avx", "avx2", "bmi1", "bmi2", "cx16", "f16c", "fma", "lahf_lm", "movbe", "popcnt", "sse4_1", "sse4_2", "ssse3", "xsave"]
      usd_per_hour  = 0.3672
    }
  }
}
