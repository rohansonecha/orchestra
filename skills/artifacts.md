# Artifacts: Show Rohan a Page or Small App

## What it does

Publishes an HTML page, a folder or a small web app at a private link that opens beside the chat in orchestra's web GUI and on Rohan's phone (`orchestra artifact publish`). Use it when Rohan asks for an artifact, page, dashboard, chart, visual, diagram, prototype or small app to look at; not for ordinary answers, code changes or task documents.

## Rules

1. Never put a secret, token or key in an artifact, nor data Rohan did not ask to see there.
2. End your reply with the link line the command prints, unchanged: `[Title](…/a/<id>)`. Rohan does not see the command's output.
3. To change an artifact, publish with `--update <id>`: the link stays the same. Do not publish a second one.

## Steps

1. Write the page in a folder of its own, outside the repo unless it belongs there:
   - One `.html` file with its CSS and JavaScript inside, and a `<title>`: it becomes the link's text.
   - It must read well at 380 px wide and at 1200 px: `<meta name="viewport" content="width=device-width, initial-scale=1">`, no fixed widths, wide tables in a box that scrolls sideways.
   - Light and dark: `<meta name="color-scheme" content="light dark">`, and colours as CSS variables with a `@media (prefers-color-scheme: dark)` set.
   - Put the data in the page. Use relative addresses (`data.json`, not `/data.json`).
2. Publish it, from inside your orchestra session:

       orchestra artifact publish page.html
       orchestra artifact publish site/                             # has an index.html
       orchestra artifact publish app/ --app "python3 server.py"    # a server

   It takes about 4 seconds. Only the files you name are sent (at most 25 MB), so publish the folder with the page, not a whole repo.
3. Paste the printed link line in your reply, with one sentence on what it shows.

An app is a command that runs in the folder and serves HTTP on `127.0.0.1:$PORT`:

- Python 3.11 with its standard library is there; Node is not. A page without a server is simpler and starts faster: use an app only when something must run on a server.
- It runs as an ordinary user, starts again after a crash and sleeps when nobody visits, so it does no work in the background. Files it must keep over an update go in `$DATA_DIR`; they are lost when the artifact ends.
- WebSockets: `new WebSocket(new URL('ws', location.href.replace(/^http/, 'ws')))`, a relative address.

Other commands: `orchestra artifact list`, `open <id>` (does it work?), `logs <id>` (what the app wrote), `delete <id>`.

Common errors:

- `the app ended with code …`: its log follows. Fix it and publish with `--update <id>`.
- `… looks like a secret` or `holds the value of …`: take it out; do not rename it.
- `cannot open …/orchestra.db`, or no network: you are in a sandbox. Ask to run the command outside it.

An artifact ends when its task is Done or deleted; its link then says so, also when the task is moved back. Publish again for a new link.

## Example

    $ orchestra artifact publish /tmp/sales/index.html
    Published version 1 in 3.6 s. Put this line in your reply to Rohan:

    [Sales by month](https://…/a/6965cd89e750)

Reply: "Here are the sales by month; March is the peak. [Sales by month](https://…/a/6965cd89e750)"
