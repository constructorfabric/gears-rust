# k6 with Server-Sent Events. k6 itself returns a response only when it is complete, and the stream of Event Broker
# has no end. The version of k6 is the same as in perfkit/stack/compose.yaml.
FROM grafana/xk6:1.5.3@sha256:b2bd5cc79adfd1c3327987ef8f27d2d5c96522ec68bdb1ebb3b94214e6aa1c6c AS builder
RUN xk6 build v2.4.0 --with github.com/phymbert/xk6-sse@v0.2.1 --output /tmp/k6

FROM grafana/k6:2.4.0@sha256:d41bb79cd8de5a7ad619b53570e3712633e8bff0937010a5c6c57a4747e7a276
COPY --from=builder /tmp/k6 /usr/bin/k6
