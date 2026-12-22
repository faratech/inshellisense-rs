const completionSpec = {
  name: "query-term",
  args: {
    generators: [
      { script: ["printf", "a\nb"], splitOn: "\n", getQueryTerm: ",", trigger: "," },
      {
        script: ["printf", "c"],
        splitOn: "\n",
        trigger: (next: string, previous: string) => next !== previous,
        getQueryTerm: (token: string) => token.slice(1),
      },
    ],
    suggestions: [{ name: "secret", hidden: true }, "shown"],
  },
};

export default completionSpec;
