# Reverse Proxy

A reverse proxy is a program that receives web requests for your server
and passes each one on to the right service. Your reverse proxy serves
`matrix-rtc.yourdomain.com` and splits its requests between two services:

- Requests for lk-jwt-service's paths (`/sfu/get`, `/healthz` and
  `/get_token`) go to lk-jwt-service on port `8081`.
- Everything else goes to LiveKit on port `7880`, including the WebSocket
  connections that callers make.

Proxies are installed in many ways, so this page gives a configuration
example for each of three (Caddy, Nginx and Traefik) and not full install
steps. Find yours below and adapt it. Replace `yourdomain.com` with your own
domain.

> [!NOTE]
> In [native mode](native.md) without lk-jwt-service, forward every request
> for `matrix-rtc.yourdomain.com` to LiveKit.

## Caddy

1. Add the following to your Caddyfile. If you are running Caddy in Docker,
   replace `localhost` with `matrix-rtc-jwt` in the first `reverse_proxy`
   line, and with `matrix-rtc-livekit` in the second.

   ```
   matrix-rtc.yourdomain.com {
       # This is matrix-rtc-jwt
       @jwt_service {
           path /sfu/get* /healthz* /get_token*
       }
       handle @jwt_service {
           reverse_proxy localhost:8081
       }
       # This is livekit
       handle {
           reverse_proxy localhost:7880 {
               header_up Connection "upgrade"
               header_up Upgrade {http.request.header.Upgrade}
           }
       }
   }
   ```

2. Restart Caddy.

## Nginx

1. Add the following to your Nginx configuration. If you are running Nginx
   in Docker, replace `localhost` with `matrix-rtc-jwt` in the first
   `proxy_pass` line, and with `matrix-rtc-livekit` in the second.

   ```
   server {
       listen 443 ssl;
       listen [::]:443 ssl;
       http2 on;
       server_name matrix-rtc.yourdomain.com;

       # Logging
       access_log /var/log/nginx/matrix-rtc.yourdomain.com.log;
       error_log /var/log/nginx/matrix-rtc.yourdomain.com.error;

       # TLS example for certificate obtained from Let's Encrypt.
       ssl_certificate /etc/letsencrypt/live/matrix-rtc.yourdomain.com/fullchain.pem;
       ssl_certificate_key /etc/letsencrypt/live/matrix-rtc.yourdomain.com/privkey.pem;

       # lk-jwt-service
       location ~ ^/(sfu/get|healthz|get_token) {
           proxy_pass http://localhost:8081;

           proxy_set_header Host $host;
           proxy_set_header X-Forwarded-Server $host;
           proxy_set_header X-Real-IP $remote_addr;
           proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
           proxy_set_header X-Forwarded-Proto $scheme;
       }
       # livekit
       location / {
          proxy_pass http://localhost:7880;
          proxy_http_version 1.1;

          proxy_set_header Connection "upgrade";
          proxy_set_header Upgrade $http_upgrade;

          proxy_set_header Host $host;
          proxy_set_header X-Forwarded-Server $host;
          proxy_set_header X-Real-IP $remote_addr;
          proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
          proxy_set_header X-Forwarded-Proto $scheme;

           # Optional timeouts per LiveKit
           proxy_read_timeout 300s;
           proxy_send_timeout 300s;
       }
   }
   ```

2. Restart Nginx.

## Traefik

These steps assume Traefik and the `matrix-rtc-jwt` and `matrix-rtc-livekit`
containers run in Docker.

1. Add `matrix-rtc-jwt` and `matrix-rtc-livekit` to your Traefik network:

   ```yaml
   services:
     matrix-rtc-jwt:
       # ...
       networks:
           - proxy # your traefik network name

     matrix-rtc-livekit:
       # ...
       networks:
           - proxy # your traefik network name

   networks:
       proxy: # your traefik network name
           external: true
   ```

2. Configure routing with one of the two methods below, labels or a config
   file.

### Traefik labels

```yaml
services:
  matrix-rtc-jwt:
    # ...
    labels:
        - "traefik.enable=true"
        - "traefik.http.routers.matrixrtcjwt.entrypoints=websecure"
        - "traefik.http.routers.matrixrtcjwt.rule=Host(`matrix-rtc.yourdomain.com`) && (PathPrefix(`/sfu/get`) || PathPrefix(`/healthz`) || PathPrefix(`/get_token`))"
        - "traefik.http.routers.matrixrtcjwt.tls=true"
        - "traefik.http.routers.matrixrtcjwt.service=matrixrtcjwt"
        - "traefik.http.services.matrixrtcjwt.loadbalancer.server.port=8081"
        - "traefik.http.routers.matrixrtcjwt.tls.certresolver=yourcertresolver" # change to your cert resolver's name
        - "traefik.docker.network=proxy" # your traefik network name

  matrix-rtc-livekit:
    # ...
    labels:
        - "traefik.enable=true"
        - "traefik.http.routers.livekit.entrypoints=websecure"
        - "traefik.http.routers.livekit.rule=Host(`matrix-rtc.yourdomain.com`)"
        - "traefik.http.routers.livekit.tls=true"
        - "traefik.http.routers.livekit.service=livekit"
        - "traefik.http.services.livekit.loadbalancer.server.port=7880"
        - "traefik.http.routers.livekit.tls.certresolver=yourcertresolver" # change to your cert resolver's name
        - "traefik.docker.network=proxy" # your traefik network name
```

### Traefik config file

```yaml
http:
    routers:
        matrixrtcjwt:
            entryPoints:
                - "websecure"
            rule: "Host(`matrix-rtc.yourdomain.com`) && (PathPrefix(`/sfu/get`) || PathPrefix(`/healthz`) || PathPrefix(`/get_token`))"
            tls:
                certResolver: "yourcertresolver" # change to your cert resolver's name
            service: matrixrtcjwt
        livekit:
            entryPoints:
                - "websecure"
            rule: "Host(`matrix-rtc.yourdomain.com`)"
            tls:
                certResolver: "yourcertresolver" # change to your cert resolver's name
            service: livekit
    services:
        matrixrtcjwt:
            loadBalancer:
                servers:
                    - url: "http://matrix-rtc-jwt:8081"
                passHostHeader: true
        livekit:
            loadBalancer:
                servers:
                    - url: "http://matrix-rtc-livekit:7880"
                passHostHeader: true
```
