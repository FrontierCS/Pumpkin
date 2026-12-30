# Pumpkin on AWS

An example for a team that runs Pumpkin on AWS, of two parts. Each works alone:

- [controller](controller/README.md) makes a [controller](../../glossary.md#controller) on an EC2 instance, which builds the images and runs the jobs of a team's members, and stops itself when idle. Its sandboxes can be anywhere.
- [sandboxes](sandboxes/README.md) lets a driver on AWS, on any machine, run each sandbox on an EC2 instance of its own.

[team](team/main.tf) is a Terraform root that uses both.

It follows Pumpkin's releases, but holds none up, so try a new tag before your team depends on it. Use the controller by its `source` at a tag. Copy the sandboxes' directory into a repository of your own, and change what you like.
