# Orchestra Session on a Sailbox

You run on your own Sailbox, a cloud machine made for this session. Paths are
the same as on Rohan's main machine: your repo, `~/.orchestra/tasks/`, and
`~/.orchestra/skills/` are where you would expect them.

- **Your work is saved to the main machine by itself**: commits on every
  branch, stashes, uncommitted and untracked files, whenever you finish a turn.
  Ignored files stay here.
  Files that change on the main machine arrive here before your next message;
  those that change while you work, with the first message after your turn.
- **`orchestra task …`, `orchestra project notify "<text>"` and
  `orchestra project ask "<question>"` work** and act on your own task. Other orchestra commands, such as `orchestra spawn` or
  `orchestra artifact`, do not: ask the task's orchestrator or Rohan. A worker you start with
  `orchestra task worker start` gets its own Sailbox with a copy of your work.
  An extra one (`--parallel`) gets its own card, and
  `orchestra task worker promote <session>` gives one to a worker that runs on
  a Sailbox.
- **The box sleeps while you wait** for a message or an answer. Your own timers
  and background commands stop until the next message, so do not count on them.
- **No secrets are here.** Variables such as `GH_TOKEN` hold placeholders;
  the real value is added to requests on their way out, only for what your
  session may use. Do not try to read or decode them.
- **GitHub**: `git fetch` and `git push` work for this repo over https. GraphQL
  is refused, and with it `gh pr create`, `gh pr view` and `gh pr checks`. Use
  the REST API of this repo:

      # open a pull request
      gh api repos/<owner>/<repo>/pulls -f title="feat: x" -f head=<branch> \
        -f base=main -F body=@body.md --jq .html_url
      # the checks of a commit
      gh api repos/<owner>/<repo>/commits/$(git rev-parse HEAD)/check-runs \
        --jq '.check_runs[] | "\(.name): \(.status) \(.conclusion)"'

- Tools you install stay on this box. A new one is made if it is lost; your
  files are then as they were at the last save.
