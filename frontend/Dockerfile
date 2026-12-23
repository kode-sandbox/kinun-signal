FROM node:26-alpine AS builder
WORKDIR /app
COPY package*.json ./
RUN npm ci
COPY . .
RUN mkdir -p /app/public
ARG NEXT_PUBLIC_API_URL
ENV NEXT_PUBLIC_API_URL=${NEXT_PUBLIC_API_URL}
RUN npm run build
RUN npm prune --omit=dev

FROM node:26-alpine AS runner
WORKDIR /app
ENV NODE_ENV=production
ENV PORT=3000
# The published alpine image lags Alpine security updates; upgrade the
# base packages at build time so Trivy stays green between image
# refreshes (e.g. busybox CVE-2026-124747).
RUN apk upgrade --no-cache
# The npm bundled with the base image carries tar 7.5.22 with HIGH
# vulnerabilities (Issue #23), and no published npm release bundles tar >= 8
# yet (11.21.2 and 12.2.3 both bundle 7.5.22). The runner only starts Next.js
# and never installs packages, so remove npm/corepack from the runtime image
# and start the server directly with node.
RUN rm -rf /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/corepack /usr/local/bin/npm /usr/local/bin/npx /usr/local/bin/corepack
COPY --from=builder --chown=node:node /app/public ./public
COPY --from=builder --chown=node:node /app/.next ./.next
COPY --from=builder --chown=node:node /app/node_modules ./node_modules
COPY --from=builder --chown=node:node /app/package.json ./package.json
USER node
EXPOSE 3000
CMD ["node", "node_modules/next/dist/bin/next", "start"]
