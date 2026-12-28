# Notes links on Windows

`hyprlayer thoughts init` links your notes into each code repository's `thoughts/` folder.

With Developer Mode on, those links are real symlinks and Git leaves the notes behind them alone. This is
the safest setup. Turn it on in Settings > System > For developers, then run `hyprlayer thoughts init` in
each repository. That also swaps the junctions Hyprlayer made for symlinks. `thoughts sync` never swaps them.

Without Developer Mode, Windows refuses symlinks and Hyprlayer uses junctions instead. Git treats a
junction as an ordinary folder, so some Git commands can reach your notes through it. Hyprlayer lowers that
risk, but doesn't remove it:

- It adds `/thoughts/` to the repository's `.git/info/exclude`.
- It makes `thoughts/` an empty Git repository with a permanent `index.lock`. Leave that file in place, even
  though Git may call it stale.
- It won't make junctions if Git is older than 2.54, or if the repository's index or history holds anything
  named `thoughts`.
- It won't make junctions in a linked worktree that sits inside another Git checkout, such as
  `project/.claude/worktrees/x`. Removing that worktree leaves `thoughts/` and its junctions behind without
  their protection, and the project's own Git can then delete your notes. An ordinary clone inside another
  repository is fine.
- If such a worktree already has junctions, they stay. Hyprlayer adds a line for it to the
  `.git/info/exclude` of each checkout around it, and warns for as long as it's there.
- `thoughts init` and `thoughts sync` check again, and warn if a branch that holds `thoughts` has appeared.
- `thoughts uninit` removes only what Hyprlayer made and names anything it keeps. If a junction someone else
  made is still anywhere in `thoughts/`, or a folder there can't be read, the `thoughts/.git` guard stays too.

Over ssh, Windows may refuse to follow the links (error 448). `thoughts sync` then keeps the old search copies
in `thoughts/searchable/`, says so, and still syncs the notes repository.

## What can still go wrong

- **Fetching a branch that holds files under `thoughts/`.** Checking it out, merging it or pulling it
  overwrites a note with the same name without asking, and switching back deletes that note. Hyprlayer can
  only warn at the next `init` or `sync`, so fetching by hand and checking out straight away is still a risk.
- **Checking out an old commit that no branch, tag or stash points to.** The check doesn't cover those.
- **Removing a worktree with junctions from inside another checkout.** `git add -f` on the folder it leaves
  behind, then `git reset --hard`, can still delete notes. So can moving the worktree or that folder before
  Hyprlayer looks again. An ignore rule in the outer checkout that brings the path back beats the added line.
  Hyprlayer warns about such a rule, but Git can still delete notes until you act on the warning. It can't
  see a rule that's only on another branch, so checking that branch out after removing the worktree is a risk
  too. Run `hyprlayer thoughts uninit` in the worktree before you remove it.
- **Running `git clean -ffdx`.** It removes `thoughts/`, though not your notes. Run `hyprlayer thoughts init`
  to bring back the links and guards, because syncing stops until then.
- **Running a Git older than 2.54 yourself.** Its `git worktree remove` can delete the notes.
- **Missing a warning.** The sync that runs after each commit hides its output. Run
  `hyprlayer thoughts status` to see any warning. It checks for risky branches and missing guards, and
  changes nothing.

Keep your notes repository pushed to a remote, so anything lost can be recovered.
