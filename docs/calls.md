# Voice and videotelephony systems

There are two ways of setting up voice and video calling for use with Matrix:

- MatrixRTC/Element Call (using a
  [LiveKit](https://github.com/livekit/livekit) backend).
- Legacy Calling (using a TURN backend).

Which of these is right for your homeserver largely depends on your preferred
client. Different clients support different calling methods, but the majority
of maintained clients that support calling are moving towards using MatrixRTC.
You can also run legacy calls and the newer MatrixRTC at the same time.

## Where to start

- To set up MatrixRTC/Element Call, see the
  [MatrixRTC documentation](calls/matrix_rtc.md).
- To set up legacy calling, see the [TURN documentation](calls/turn.md).

> [!NOTE]
> If you are also setting up MatrixRTC, additionally review the
> [External TURN Integration](calls/matrix_rtc/turn.md#external-turn-integration)
> section of the MatrixRTC documentation.
