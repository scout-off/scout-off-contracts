# DEPRECATED — this file is NOT the backend image.
#
# The single canonical backend Dockerfile is `Dockerfile.backend` (used by
# docker-compose.yml and .github/workflows/backend-docker.yml). This file is
# kept only as a thin alias so older `docker build -t scoutchain-backend .`
# invocations keep working; it delegates to Dockerfile.backend.
#
# Build the backend with:
#   docker build -f Dockerfile.backend -t scoutchain-backend .
FROM node:20-slim AS backend
WORKDIR /app
COPY package.json package-lock.json* ./
COPY prisma ./prisma
RUN if [ -f package-lock.json ]; then npm ci; else npm install; fi
COPY tsconfig.json tsconfig.docker.json ./
COPY src ./src
RUN npx prisma generate && npx tsc -p tsconfig.docker.json

FROM node:20-slim
RUN apt-get update && apt-get install -y --no-install-recommends openssl ca-certificates && rm -rf /var/lib/apt/lists/*
ENV NODE_ENV=production
WORKDIR /app
COPY package.json package-lock.json* ./
COPY prisma ./prisma
RUN if [ -f package-lock.json ]; then npm ci --omit=dev --ignore-scripts; else npm install --omit=dev --ignore-scripts; fi \
    && npm cache clean --force
COPY --from=backend /app/node_modules/.prisma ./node_modules/.prisma
COPY --from=backend /app/dist ./dist
RUN chown -R node:node /app
USER node
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:'+(process.env.PORT||3000)+'/healthz').then(r=>process.exit(r.ok?0:1),()=>process.exit(1))"
CMD ["node", "dist/server.js"]
