Based on smithay-clipboard 0.7.3 (MIT), https://github.com/Smithay/smithay-clipboard.

The worker bounds incoming selection data to 32 KiB and expires an unresponsive
offer after one second. The event loop removes the read source before reporting
a timeout so a late reply cannot be consumed by the next paste. No extra thread
or periodic wakeup is required.
