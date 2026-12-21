# Play Addon

Self-hostable Nuvio stream addon wrapping the Rust `play-engine` resolver and signed HLS proxy from `github.com/jreoka/play`. No catalogs, no accounts, no required environment variables.

## Quick start

```bash
docker compose up -d
```

Health check:

```bash
curl http://localhost:7070/health
curl http://localhost:7070/manifest.json
```

All configuration is optional. Copy `.env.example` to `.env` if you want to set `PLAY_PUBLIC_URL`, `PLAY_PLAYBACK_MODE` (`proxy`, `auto`, or `direct`), `PLAY_TOKEN_SECRET`, or `TMDB_API_KEY`.

## Reverse proxy (`https://addon.dill.moe`)

### Caddy

```caddyfile
addon.dill.moe {
    reverse_proxy 127.0.0.1:7070
}
```

### nginx

```nginx
server {
    listen 443 ssl http2;
    server_name addon.dill.moe;

    location / {
        proxy_pass http://127.0.0.1:7070;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_buffering off;
    }
}
```

## Install in Nuvio

Open `https://addon.dill.moe` to copy the manifest URL, or paste:

```
https://addon.dill.moe/manifest.json
```

into Nuvio under **Addons → Add addon URL**.
