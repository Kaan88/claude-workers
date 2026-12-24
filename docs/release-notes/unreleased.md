Every Claude model reports its context window again, also when the Gateway offers many.

- With many Claude models, the check at startup ran out of time before it reached the last ones, for example Sonnet 5.6. Clients then assumed a small window or refused to start. The Gateway now remembers each window, confirms them while it serves and skips a model that does not answer.
- The Gateway starts faster: it no longer waits for windows it already knows.
