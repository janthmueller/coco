# Changelog

## v0.15.0

- Manage workspaces across your machines. A Home keeps the workspace's files and conversation; a Worker can run commands on another machine.
- Import or clone a repository onto a Home, then create, open, and manage its workspaces from your usual terminal.
- Move a workspace between Homes with a preflight check. CoCo verifies the worktree and conversation at the destination before removing the source.
- See where a workspace runs and whether its executor is active. Compatible Linux Workers can also report resource usage and enforce workspace limits.
- Use `coco doctor` to check a particular workspace, and reuse conversation context when creating a workspace on the same Home.

## Earlier releases

See the [GitHub Releases archive](https://github.com/janthmueller/coco/releases) for earlier releases and downloads.
