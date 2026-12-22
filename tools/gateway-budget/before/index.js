import { capture, checkContinuations } from "../budget.js"

export default {
  id: "gateway-budget-before",
  async setup(ctx) {
    await ctx.session.hook("context", async draft => {
      if (draft.model.providerID !== "home-gateway") return
      await checkContinuations(draft, input => ctx.session.context(input))
      capture(draft)
    }, { providerID: "home-gateway" })
  },
}
