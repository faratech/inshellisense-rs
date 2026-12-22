const completionSpec: Fig.Spec = {
  name: "query-term",
  args: {
    generators: [
      { script: ["printf", "a\nb"], splitOn: "\n", getQueryTerm: ",", trigger: "," },
      {
        script: ["printf", "c"],
        splitOn: "\n",
        trigger: (next, previous) => next !== previous,
        getQueryTerm: (token) => token.slice(1),
      },
    ],
    suggestions: [{ name: "secret", hidden: true }, "shown"],
  },
};

export default completionSpec;
