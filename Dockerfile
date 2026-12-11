FROM registry.gitlab.rylanswebsite.com/rylan-meilutis/rust-docker-builder:latest AS builder
ARG PI_BUILD=""
ARG TESTING=""
ARG FRONTEND_DEV=""
ARG BINARYEN_VERSION=117

LABEL authors="rylan"

# Install dependencies for build script and map downloader
RUN set -e; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
        ca-certificates \
        python3 \
        curl \
        libudev-dev \
        pkg-config \
        cmake \
        xz-utils; \
    rm -rf /var/lib/apt/lists/* /var/cache/apt/*

# Directory creation
WORKDIR /app
RUN mkdir -p backend/src
RUN mkdir -p backend/data
RUN mkdir -p backend/comms
RUN mkdir -p backend/users
RUN mkdir -p map_downloader/src
RUN mkdir -p frontend/dist/public

# Backend crate (no data/)
COPY backend/Cargo.toml backend/
COPY backend/src backend/src
COPY backend/layout backend/layout
COPY backend/calibration backend/calibration
COPY backend/comms backend/comms
COPY backend/config backend/config
COPY backend/build.py backend/

# Map downloader crate
COPY map_downloader/Cargo.toml map_downloader/
COPY map_downloader/src map_downloader/src

# Keep the workspace sender member available to Cargo during backend builds.
COPY video_sender/Cargo.toml video_sender/
COPY video_sender/src video_sender/src
COPY video_sender/config.example.json video_sender/
COPY shared shared

# Top-level workspace manifest and main build script
COPY Cargo.toml ./
COPY build.py ./
COPY scripts/prepare_frontend_source.py scripts/remote_build.py scripts/station_view.py scripts/build_usage.py scripts/
COPY scripts/buildview scripts/buildview
COPY entrypoint.sh ./

# Run all builds for the workspace
RUN chmod +x entrypoint.sh

RUN cargo update && cargo fetch

# Build args:
# - PI_BUILD="TRUE" -> ./build.py pi_build (raspberry_pi feature)
# - TESTING="TRUE"  -> the image starts in testing mode (GS_STATION_MODE=testing);
#   the binary is the same, it holds every station mode
ARG FRONTEND_SOURCE_REVISION=""
RUN set -e; \
    echo "Frontend cache revision: ${FRONTEND_SOURCE_REVISION}"; \
    args=""; \
    if [ -n "${PI_BUILD}" ] && [ "${PI_BUILD}" = "TRUE" ]; then \
        echo "PI_BUILD='${PI_BUILD}' → enabling pi_build"; \
        args="$args pi_build"; \
    else \
        echo "PI_BUILD not set to 'TRUE'"; \
    fi; \
    if [ -n "${TESTING}" ] && [ "${TESTING}" = "TRUE" ]; then \
        echo "TESTING='${TESTING}' → enabling testing"; \
        args="$args testing"; \
    else \
        echo "TESTING not set to 'TRUE'"; \
    fi; \
    if [ -n "${FRONTEND_DEV}" ] && [ "${FRONTEND_DEV}" = "TRUE" ]; then \
        echo "FRONTEND_DEV='${FRONTEND_DEV}' → using frontend dev branch"; \
        args="$args --frontend-dev"; \
    else \
        echo "FRONTEND_DEV not set to 'TRUE' → using frontend main branch"; \
    fi; \
    if [ -n "$args" ]; then \
        echo "→ ./build.py$args"; \
        GROUNDSTATION_NO_PARALLEL=1 ./build.py $args; \
    else \
        echo "→ ./build.py"; \
        GROUNDSTATION_NO_PARALLEL=1 ./build.py; \
    fi

RUN cargo build --release -p map_downloader


FROM debian:stable-slim

LABEL authors="Rylan Meiluits"

# Station mode at start; TESTING=TRUE selects testing mode. A mode switched
# from the UI is saved and wins on the next start.
ARG TESTING=""
ENV GS_STATION_MODE=${TESTING:+testing}

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/*

WORKDIR /app

RUN mkdir -p /app/backend/data \
    /app/backend/layout \
    /app/backend/calibration \
    /app/backend/comms \
    /app/backend/users \
    /app/frontend/dist/public \
    /app/map_downloader

COPY --from=builder /app/backend/calibration /app/backend/calibration/
COPY --from=builder /app/backend/comms /app/backend/comms/
COPY --from=builder /app/backend/layout /app/backend/layout/
COPY --from=builder /app/target/release/groundstation_backend /app/
COPY --from=builder /app/target/release/map_downloader /app/map_downloader/
COPY --from=builder /app/frontend/dist/public /app/frontend/dist/public/
COPY --from=builder /app/entrypoint.sh /app/

EXPOSE 3000 3443
ENTRYPOINT ["/app/entrypoint.sh"]
