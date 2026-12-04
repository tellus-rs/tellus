### Logged errors carry their whole source chain

Every event tellus logs about an error now carries the error's message followed by the messages of
all its sources in the field `error`, joined with ": ", in text and in JSON alike. Before, most
events logged only the error's own message, and some added the first source in a field `source`.
That field is gone, so a log query or alert matching on `source` has to match on `error` instead.
