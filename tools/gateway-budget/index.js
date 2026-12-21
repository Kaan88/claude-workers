import { fit } from "./budget.js"

export default {
  id: "gateway-budget",
  async setup(ctx) {
    await ctx.session.hook("context", async draft => {
      if (draft.model.providerID !== "home-gateway") return
      await fit(draft, () => ctx.model.list())
    }, { providerID: "home-gateway" })
  },
}
