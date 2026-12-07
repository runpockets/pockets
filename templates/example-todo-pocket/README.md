# `__POCKET_NAME__`

A guided example Pocket for [Pockets](https://github.com/runpockets/pockets): a
dependency-free Node todo list with an indigo accent theme, dark/light toggle,
completion counter, and persistent JSON storage under `/data`.

## Run in Pockets

1. Install [Pockets](https://github.com/runpockets/pockets) if you haven't
   already.
2. Add this Pocket from GitHub via **New pocket → GitHub** (or
   `pockets add <owner/repo>`), or link a local clone with `pockets link .`.
3. Open it in Pockets and click **Start** in **Live Preview Workspace** to try
   it immediately, or click **Build & start** to install it as a persistent
   local Pocket.

## Endpoints

- `GET /`: Todo list web app
- `GET /health`: `200` with `{"status":"ok"}`
- `GET /api/todos`, `POST /api/todos`, `PATCH /api/todos/:id`, `DELETE /api/todos/:id`

## Local development

```sh
HOST=127.0.0.1 DATA_DIR=./data npm start
npm test
```
