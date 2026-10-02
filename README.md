# Poker Server

## Local Supabase PokerDev

The server reads `DATABASE_URL` from `.env` and uses SQLx to connect to the Supabase local PostgreSQL project `PokerDev`. Apply `db/schema.sql` to the database before starting the server. The server stores guest users and hashed guest sessions in `users` and `sessions`, and stores newly created games in `games`.

Start the Supabase DB and get connection string.

Copy `.env.example` to `.env` and replace the placeholder password using the Supabase connection string. Do not commit `.env` or share its contents. Set `COOKIE_SECURE=false` for local HTTP development. In production behind HTTPS, set `COOKIE_SECURE=true`.

Run the server from this directory so dotenv loads `.env`:

```sh
cargo run
```

Guest sessions remain valid across server restarts until their 30-day expiration. The session cookie contains a random token; only its SHA-256 hash is stored in PostgreSQL. Game IDs are database UUIDs. Live game state, including player connections, chip changes, pot, and history, is still held in process memory and is not restored after restart.
