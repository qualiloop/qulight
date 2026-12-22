# Explore a week of sample traces

[Download the sample ZIP](https://github.com/qualiloop/qulight/raw/refs/heads/main/examples/sample-traces/qulight-demo.zip)
and extract it. The example contains 128 synthetic traces, 65 sessions and 599 spans.
It needs Python 3.9 or newer and a [Qulight binary](../../docs/install.md).
It uses no API keys or live model calls.

1. In an empty directory, start a temporary server on port 28716.

   ```sh
   qulight serve --data-dir ./demo-data --http-listen 127.0.0.1:28716 --grpc-listen off
   ```

2. In another terminal, open the extracted folder and run `python3 load_demo.py`
   or `python load_demo.py` on Windows. The loader updates the timestamps and sends
   the sample to that local server.
3. Open <http://127.0.0.1:28716/>, select **7d**, and search for `1042`.
   Open **Order status** and compare the tool result with the final answer.
   Did the lookup actually return a shipping date?

Press Ctrl+C in the server terminal when finished. The sample stays in `demo-data`.
