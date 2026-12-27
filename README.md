# Music Index Cover Runner

The cover runner reads a Music Index catalog and makes small WebP copies of its cover images.
It stores its state in SQLite and checks the originals for changes.
The runner starts a run at startup and then starts one each hour. Use `--once` for one run.
The runner uses the AGPL-3.0-only license. [LICENSE](LICENSE)

ADR 0161 defines the cover addresses, image rules and limits.
ADR 0160 defines the repository, release and deployment rules.

An ADR is a decision record. These two records are in the repository of the Music Index site, which is not public.

## Runner settings

| Setting | Default | Use |
| --- | --- | --- |
| `COVERS_OUT` | `/art` | Folder for the cover copies. |
| `COVERS_STATE` | `/state/covers.sqlite` | SQLite state file. |
| `COVERS_WORK` | `/state/work` | Work folder for downloads and image conversion. |
| `SQLITE_TMPDIR` | `/state` in Compose. SQLite selects a temporary folder when this setting is unset. | Folder for SQLite temporary files. |
| `COVERS_INDEX` | `https://api.musicindex.org` | Base URL of the catalog API. |
| `COVERS_CONTACT_URL` | `https://musicindex.org` | Contact URL in the User-Agent header of catalog and image requests. |

## Deploy a release

For the first public release, set the GHCR package visibility to public after the workflow publishes the image.

Install `rsync` on your computer and on the VPS. Make sure you can connect to the VPS with SSH.

| Setting | Default | Use |
| --- | --- | --- |
| `VPS` | Required | SSH target of the VPS. |
| `VPS_DIR` | Required | Runner folder on the VPS. |
| `COVERS_ART_DIR` | Required | Art folder on the VPS. Compose mounts this folder at `/art`. |
| `GHCR_PREFIX` | Unset | Optional registry and owner. The script adds `/musicindex-covers` to set `COVERS_IMAGE`. |
| `COVERS_INDEX` | `https://api.musicindex.org` | Optional catalog API override. |
| `COVERS_CONTACT_URL` | `https://musicindex.org` | Optional contact URL override. |
| `COVERS_IMAGE` | `ghcr.io/inthemorning/musicindex-covers` | Image name in the Compose `.env` file. |
| `COVERS_VERSION` | Required | Image tag in the Compose `.env` file. The script sets it from the command argument. |
| `DEPLOY_WAIT_SECONDS` | `1800` | Longest time that the script waits for the image. |

1. Install Docker with Compose on the VPS.
2. Copy `deploy.env.example` to `deploy.env`.
3. Set the values for your server in `deploy.env`. The script uses environment values before values from this file.
4. On the VPS, create the art folder with the user and group of the container.

   ```sh
   sudo install -d -o 10001 -g 10001 /srv/www/example.org/art
   ```

5. Use the deploy script from your computer. Use the version of a published image.

   ```sh
   ./deploy.sh 0.2.4
   ```

The script transfers `compose.yaml` to the VPS. Then it pulls the image on the VPS.
It writes `.env` and updates the container only after the VPS has the image.

The script examines the container two times, 20 seconds apart.
It stops with an error if the container does not run or if Docker starts it again in that time.

You can start the script immediately after you push the tag of a release.
While the VPS cannot pull the image, the script tries again each 15 seconds.
For an image from `ghcr.io`, the script also reads the state of the Release run of the tag from GitHub.
The script uses `curl` and the `origin` remote of this folder for that check.
It stops with a message in these conditions:

- GitHub has no Release run for the tag after 60 seconds.
- The Release run failed.
- The Release run is complete, but the VPS cannot pull the image.
- The time of `DEPLOY_WAIT_SECONDS` is over.

## Count the covers in the state

Use these counts before and after a change of the copy rules (ADR 0161 R-COVER-5 item 9 and R-COVER-8).
The image has no `sqlite3` command. Copy the state file from the container, then read the copy.
Use these commands in the runner folder on the VPS.

```sh
docker compose cp covers:/state/covers.sqlite covers-copy.sqlite
```

This command gives the count of the covers with a URL path that ends in `.gif`.
The first run of a release with schema version 2 downloads each of these covers one time.

```sh
sqlite3 covers-copy.sqlite "SELECT count(*) FROM covers WHERE done AND lower(CASE WHEN instr(url, '?') > 0 THEN substr(url, 1, instr(url, '?') - 1) ELSE url END) LIKE '%.gif'"
```

This command gives the total of the bytes of the copies. The limit is 2 GiB.
The copies of each feed have a limit of 64 MiB. A shared cover counts for each feed that uses it.
The runner stops downloads when less than 5 MiB remains before the total limit or the 5 GiB disk space reserve.

```sh
sqlite3 covers-copy.sqlite "SELECT sum(bytes_192 + bytes_512) FROM covers"
```

Remove `covers-copy.sqlite` after the counts.

## Build the image locally

Use this command from the root of the cover repository.

```sh
docker build --platform linux/amd64 -t musicindex-covers:local .
```

## Serve the cover copies

Add this map to the nginx `http` block.

```nginx
map $status $musicindex_art_cache_control {
    default "no-store";
    200 "public, max-age=604800";
    206 "public, max-age=604800";
    304 "public, max-age=604800";
}
```

Add this location to the HTTPS server block for `example.org`. Set `root` to the parent of the art folder.

```nginx
location ^~ /art/v1/ {
    root /srv/www/example.org;
    add_header Cache-Control $musicindex_art_cache_control always;
    add_header Content-Security-Policy "frame-ancestors 'none'; base-uri 'none'; object-src 'none'" always;
    add_header X-Frame-Options "DENY" always;
    add_header X-Content-Type-Options "nosniff" always;
    add_header Referrer-Policy "strict-origin-when-cross-origin" always;
    access_log off;
    log_not_found off;
    try_files $uri =404;
    types { image/webp webp; }
}
```

Add `image_cache` to the node service list at `/.well-known/musicindex.json`. Use the public base URL of the art folder.

```json
{
  "version": 1,
  "index": "https://index.example.org",
  "image_cache": "https://example.org/art"
}
```
